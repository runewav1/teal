//! Terminal page storage.
//!
//! This is a port of `src/terminal/page.zig`. A page is a single
//! page-aligned, zero-filled allocation holding the row headers, the cell
//! grid, and all managed storage (styles, graphemes, strings, and hyperlinks)
//! as offsets from the page base. That makes a page self-contained and lets a
//! whole page be cloned with one linear copy.
//!
//! The fixed-layout [`Cell`] and [`Row`] types are at the top, followed by the
//! capacity and layout calculation, and then the [`Page`] operations.
//!
//! # Divergence from Ghostty
//!
//! - Backing memory comes from [`super::page_alloc::PageAlloc`].
//! - Calls that take raw row/cell pointers are marked `unsafe`, since the
//!   caller must guarantee that they belong to the page.
//! - Integrity checks are not run automatically on every operation; call
//!   [`Page::verify_integrity`] explicitly.

use super::bitmap_allocator::BitmapAllocator;
use super::hash_map::AutoOffsetHashMap;
use super::hyperlink;
use super::page_alloc::PageAlloc;
use super::size::{Offset, OffsetBuf, OffsetSlice, get_offset};
use super::style;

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
/// | fractional text sizing (Teal) | 48-59 |
/// | text block scale or continuation flag (Teal) | 60-63 |
///
/// A text block anchor uses the three unused codepoint padding bits for its
/// unscaled width. Its continuation cells reuse the sizing field for offsets
/// from the anchor, leaving their codepoint and style fields intact.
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
const FRACTIONAL_SIZE_SHIFT: u32 = 48;

const TAG_MASK: u64 = 0b11 << CONTENT_TAG_SHIFT;
const CONTENT_CODEPOINT_MASK: u64 = 0x1F_FFFF << CONTENT_SHIFT;
const CONTENT_PALETTE_MASK: u64 = 0xFF << CONTENT_SHIFT;
const STYLE_ID_MASK: u64 = 0xFFFF << STYLE_ID_SHIFT;
const WIDE_MASK: u64 = 0b11 << WIDE_SHIFT;
const PROTECTED_BIT: u64 = 1 << PROTECTED_SHIFT;
const HYPERLINK_BIT: u64 = 1 << HYPERLINK_SHIFT;
const SEMANTIC_MASK: u64 = 0b11 << SEMANTIC_SHIFT;
const FRACTIONAL_SIZE_MASK: u64 = 0xFFF << FRACTIONAL_SIZE_SHIFT;
const BLOCK_WIDTH_SHIFT: u32 = 23;
const BLOCK_NATURAL: u64 = 1 << WIDE_SHIFT;
const BLOCK_SCALE_SHIFT: u32 = 60;
const BLOCK_CONTINUATION: u64 = 1 << 63;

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
/// The packed 24-bit color is stored directly in the cell's content bits.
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

    pub(super) const MASK_TEXT_BLOCK: u64 = 0xF << BLOCK_SCALE_SHIFT;

    pub(crate) const MASK_HYPERLINK: u64 = HYPERLINK_BIT;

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

    pub const fn set_content_tag(&mut self, tag: ContentTag) {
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
        // Text-block cells never use the wide/spacer encoding; the bits carry
        // the natural-width flag instead. They are always narrow for layout.
        if self.is_text_block() {
            return Wide::Narrow;
        }
        Wide::from_u8((self.0 & WIDE_MASK) >> WIDE_SHIFT)
    }

    pub const fn set_wide(&mut self, wide: Wide) {
        self.0 = (self.0 & !WIDE_MASK) | ((wide as u64) << WIDE_SHIFT);
    }

    /// Optional OSC 66 layout on the cell that holds the grapheme.
    pub fn fractional_size(self) -> Option<super::text_sizing::FractionalSize> {
        if self.0 & BLOCK_CONTINUATION != 0 {
            return None;
        }
        super::text_sizing::FractionalSize::from_bits(
            ((self.0 & FRACTIONAL_SIZE_MASK) >> FRACTIONAL_SIZE_SHIFT) as u16,
        )
    }

    pub const fn is_text_block(self) -> bool {
        self.0 & Self::MASK_TEXT_BLOCK != 0
    }

    pub fn text_block(self) -> Option<super::text_sizing::TextBlock> {
        let scale = ((self.0 >> BLOCK_SCALE_SHIFT) & 7) as u8;
        if scale == 0 || self.0 & BLOCK_CONTINUATION != 0 {
            return None;
        }
        Some(super::text_sizing::TextBlock {
            width: ((self.0 >> BLOCK_WIDTH_SHIFT) & 7) as u8,
            scale,
            fraction: self.fractional_size(),
            natural: self.0 & BLOCK_NATURAL != 0,
        })
    }

    pub const fn text_block_natural(self) -> bool {
        self.0 & BLOCK_NATURAL != 0
    }

    pub fn text_block_offset(self) -> Option<(u16, u16)> {
        (self.0 & BLOCK_CONTINUATION != 0).then(|| {
            let bits = self.0 >> FRACTIONAL_SIZE_SHIFT;
            ((bits & 63) as u16, ((bits >> 6) & 7) as u16)
        })
    }

    pub(super) fn set_text_block(&mut self, block: super::text_sizing::TextBlock) {
        self.0 |= (u64::from(block.width) << BLOCK_WIDTH_SHIFT)
            | (u64::from(block.scale) << BLOCK_SCALE_SHIFT);
        if block.natural {
            self.0 |= BLOCK_NATURAL;
        } else {
            self.0 &= !BLOCK_NATURAL;
        }
        if let Some(fraction) = block.fraction {
            self.set_fractional_size(fraction);
        }
    }

    pub(super) fn set_text_block_offset(&mut self, x: u16, y: u16) {
        self.0 |= BLOCK_CONTINUATION | (u64::from(x | (y << 6)) << FRACTIONAL_SIZE_SHIFT);
    }

    pub(super) fn set_fractional_size(&mut self, size: super::text_sizing::FractionalSize) {
        self.0 =
            (self.0 & !FRACTIONAL_SIZE_MASK) | (u64::from(size.bits()) << FRACTIONAL_SIZE_SHIFT);
    }

    pub const fn is_protected(self) -> bool {
        self.0 & PROTECTED_BIT != 0
    }

    pub const fn set_protected(&mut self, value: bool) {
        if value {
            self.0 |= PROTECTED_BIT;
        } else {
            self.0 &= !PROTECTED_BIT;
        }
    }

    pub const fn is_hyperlink(self) -> bool {
        self.0 & HYPERLINK_BIT != 0
    }

    pub const fn set_hyperlink(&mut self, value: bool) {
        if value {
            self.0 |= HYPERLINK_BIT;
        } else {
            self.0 &= !HYPERLINK_BIT;
        }
    }

    pub const fn semantic_content(self) -> SemanticContent {
        SemanticContent::from_u8((self.0 & SEMANTIC_MASK) >> SEMANTIC_SHIFT)
    }

    pub const fn set_semantic_content(&mut self, value: SemanticContent) {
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
        if self.is_text_block() {
            return false;
        }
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
    pub fn has_text_any(cells: &[Self]) -> bool {
        cells.iter().any(|cell| cell.has_text())
    }

    /// Returns true if every cell in the set is empty.
    pub fn is_empty_all(cells: &[Self]) -> bool {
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
    pub(crate) const MASK_DIRTY: u64 = 1 << ROW_DIRTY_SHIFT;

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

    const fn flag(&self, shift: u32) -> bool {
        self.0 & (1 << shift) != 0
    }

    const fn set_flag(&mut self, shift: u32, value: bool) {
        if value {
            self.0 |= 1 << shift;
        } else {
            self.0 &= !(1 << shift);
        }
    }

    pub const fn wrap(self) -> bool {
        self.flag(ROW_WRAP_SHIFT)
    }

    pub const fn set_wrap(&mut self, value: bool) {
        self.set_flag(ROW_WRAP_SHIFT, value);
    }

    pub const fn wrap_continuation(self) -> bool {
        self.flag(ROW_WRAP_CONTINUATION_SHIFT)
    }

    pub const fn set_wrap_continuation(&mut self, value: bool) {
        self.set_flag(ROW_WRAP_CONTINUATION_SHIFT, value);
    }

    pub const fn grapheme(self) -> bool {
        self.flag(ROW_GRAPHEME_SHIFT)
    }

    pub const fn set_grapheme(&mut self, value: bool) {
        self.set_flag(ROW_GRAPHEME_SHIFT, value);
    }

    pub const fn styled(self) -> bool {
        self.flag(ROW_STYLED_SHIFT)
    }

    pub const fn set_styled(&mut self, value: bool) {
        self.set_flag(ROW_STYLED_SHIFT, value);
    }

    pub const fn hyperlink(self) -> bool {
        self.flag(ROW_HYPERLINK_SHIFT)
    }

    pub const fn set_hyperlink(&mut self, value: bool) {
        self.set_flag(ROW_HYPERLINK_SHIFT, value);
    }

    pub const fn semantic_prompt(self) -> SemanticPrompt {
        SemanticPrompt::from_u8((self.0 & ROW_SEMANTIC_PROMPT_MASK) >> ROW_SEMANTIC_PROMPT_SHIFT)
    }

    pub const fn set_semantic_prompt(&mut self, value: SemanticPrompt) {
        self.0 =
            (self.0 & !ROW_SEMANTIC_PROMPT_MASK) | ((value as u64) << ROW_SEMANTIC_PROMPT_SHIFT);
    }

    pub const fn kitty_virtual_placeholder(self) -> bool {
        self.flag(ROW_KITTY_PLACEHOLDER_SHIFT)
    }

    pub const fn set_kitty_virtual_placeholder(&mut self, value: bool) {
        self.set_flag(ROW_KITTY_PLACEHOLDER_SHIFT, value);
    }

    pub const fn dirty(self) -> bool {
        self.flag(ROW_DIRTY_SHIFT)
    }

    pub const fn set_dirty(&mut self, value: bool) {
        self.set_flag(ROW_DIRTY_SHIFT, value);
    }

    pub const fn blank(self) -> bool {
        self.flag(ROW_BLANK_SHIFT)
    }

    pub const fn set_blank(&mut self, value: bool) {
        self.set_flag(ROW_BLANK_SHIFT, value);
    }

    /// Mark the row dirty and not blank. Call this after writing cells.
    pub const fn mark_written(&mut self) {
        self.0 = (self.0 | 1 << ROW_DIRTY_SHIFT) & !(1 << ROW_BLANK_SHIFT);
    }

    /// Mark a cleared row dirty and blank in one write.
    pub const fn mark_cleared(&mut self) {
        self.0 |= (1 << ROW_DIRTY_SHIFT) | (1 << ROW_BLANK_SHIFT);
    }

    /// Returns true if this row has any managed memory outside of the row
    /// structure (graphemes, styles, hyperlinks).
    pub const fn managed_memory(self) -> bool {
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
/// of such constants, and so on). The masks are still derived from the same
/// bit-position constants as the accessors, so there is one source of truth.
///
/// Group operations use small, constant-sized loops suitable for
/// auto-vectorization.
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

/// The size of this page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// The comptime-known minimum page size of the target.
///
/// Used for page alignment and rounding. The values are specified per target.
#[cfg(target_os = "wasi")]
pub const PAGE_SIZE_MIN: usize = 64 * 1024;

#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
pub const PAGE_SIZE_MIN: usize = 16 * 1024;

#[cfg(not(any(
    target_os = "wasi",
    all(target_vendor = "apple", target_arch = "aarch64")
)))]
pub const PAGE_SIZE_MIN: usize = 4 * 1024;

/// The cache line size used for cell-array alignment.
///
/// Use 128 bytes for x86_64 and aarch64 (Intel's spatial prefetcher pulls
/// pairs of 64-byte lines, and some ARM cores have 128-byte lines).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub const CACHE_LINE: usize = 128;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub const CACHE_LINE: usize = 64;

/// The alignment of the start of a page's cell array. Aligning to a cache
/// line means row cells always start on a cache line.
pub const CELLS_ALIGN: usize = {
    let cache = if CACHE_LINE < PAGE_SIZE_MIN {
        CACHE_LINE
    } else {
        PAGE_SIZE_MIN
    };
    if std::mem::align_of::<Cell>() > cache {
        std::mem::align_of::<Cell>()
    } else {
        cache
    }
};

// The page layout arithmetic assumes power-of-two alignments.
const _: () = assert!(PAGE_SIZE_MIN.is_power_of_two());
const _: () = assert!(CACHE_LINE.is_power_of_two());
const _: () = assert!(CELLS_ALIGN <= PAGE_SIZE_MIN);

const GRAPHEME_CHUNK_LEN: usize = 4;

/// Four codepoints, each stored as a `u32`.
const GRAPHEME_CHUNK: usize = GRAPHEME_CHUNK_LEN * std::mem::size_of::<u32>();

/// The maximum number of codepoints in one grapheme cluster.
pub const GRAPHEME_MAX_LEN: usize = 64;

type GraphemeAlloc = BitmapAllocator<GRAPHEME_CHUNK>;

const GRAPHEME_COUNT_DEFAULT: usize = GraphemeAlloc::BITMAP_BIT_SIZE;

/// The default number of bytes available for grapheme data.
pub const GRAPHEME_BYTES_DEFAULT: usize = GRAPHEME_COUNT_DEFAULT * GRAPHEME_CHUNK;

/// The mapping of cell offset to grapheme data offset.
type GraphemeMap = AutoOffsetHashMap<Offset<Cell>, OffsetSlice<u32>, 100>;

const STRING_CHUNK: usize = 32;
pub(crate) type StringAlloc = BitmapAllocator<STRING_CHUNK>;
const STRING_COUNT_DEFAULT: usize = StringAlloc::BITMAP_BIT_SIZE;

/// The default number of bytes available for strings.
pub const STRING_BYTES_DEFAULT: usize = STRING_COUNT_DEFAULT * STRING_CHUNK;

const HYPERLINK_COUNT_DEFAULT: usize = 4;

/// The default number of bytes for the hyperlink set.
pub const HYPERLINK_BYTES_DEFAULT: usize = HYPERLINK_COUNT_DEFAULT * hyperlink::SET_ITEM_SIZE;

/// The number of cells with a hyperlink supported per unique hyperlink.
pub const HYPERLINK_CELL_MULTIPLIER: usize = 16;

/// The default number of cells with a hyperlink.
pub const HYPERLINK_CELLS_DEFAULT: usize = HYPERLINK_COUNT_DEFAULT * HYPERLINK_CELL_MULTIPLIER;

/// The capacity of a page.
///
/// Every field can be maxed out and still fit in a 64-bit address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// Number of columns and rows we can know about.
    pub cols: u16,
    pub rows: u16,

    /// Number of unique styles that can be used on this page.
    pub styles: u16,

    /// Number of bytes to allocate for the hyperlink set.
    pub hyperlink_bytes: u16,

    /// Number of cells with a hyperlink that the hyperlink map can hold.
    pub hyperlink_cells: u16,

    /// Number of bytes to allocate for grapheme data.
    pub grapheme_bytes: u32,

    /// Number of bytes to allocate for strings.
    pub string_bytes: u32,
}

impl Default for Capacity {
    fn default() -> Self {
        Self {
            cols: 0,
            rows: 0,
            styles: 16,
            hyperlink_bytes: HYPERLINK_BYTES_DEFAULT as u16,
            hyperlink_cells: HYPERLINK_CELLS_DEFAULT as u16,
            grapheme_bytes: GRAPHEME_BYTES_DEFAULT as u32,
            string_bytes: STRING_BYTES_DEFAULT as u32,
        }
    }
}

/// The changes to make in [`Capacity::adjust`]. Fields left as `None` are
/// unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct Adjustment {
    /// The new number of columns. The number of rows changes to fit.
    pub cols: Option<u16>,
}

impl Capacity {
    /// Returns the maximum number of columns that can be used with this
    /// capacity while still fitting at least one row.
    ///
    /// Returns `None` if even a single column cannot fit.
    pub fn max_cols(self) -> Option<u16> {
        let available = self.available_bytes_for_grid();

        // A single row's header occupies a whole cell-aligned region ahead
        // of the cells. If we can't even fit that, return None.
        let row_region = align_forward(std::mem::size_of::<Row>(), CELLS_ALIGN);
        if available <= row_region {
            return None;
        }

        // The math below ignores the metadata of a row.
        let max_cols = (available - row_region) / std::mem::size_of::<Cell>();

        Some(max_cols.min(usize::from(u16::MAX)) as u16)
    }

    /// Returns a copy of this capacity with the requested changes applied,
    /// without making the page use any more memory.
    ///
    /// Changing the number of columns changes how much memory each row needs.
    /// To stay within the original memory size, the number of rows changes to
    /// match. All other fields are left unchanged.
    ///
    /// Returns [`CapacityError::OutOfMemory`] if not even one row of the
    /// requested width fits.
    pub fn adjust(self, req: Adjustment) -> Result<Self, CapacityError> {
        let mut adjusted = self;
        if let Some(cols) = req.cols {
            adjusted.cols = cols;
            adjusted = adjusted
                .fit_rows(Page::layout(self).total_size)
                .ok_or(CapacityError::OutOfMemory)?;
        }

        Ok(adjusted)
    }

    /// Returns a copy of this capacity with as many rows as fit in
    /// `total_size` bytes, or `None` if not even one row fits.
    ///
    /// All other fields are unchanged. It never has more than
    /// `u16::MAX` rows.
    pub fn fit_rows(self, total_size: usize) -> Option<Self> {
        let meta_size = Page::meta_layout(self).total_size;
        if meta_size >= total_size {
            return None;
        }

        // The size per row is the row metadata itself plus the cells.
        let bytes_per_row =
            std::mem::size_of::<Row>() + std::mem::size_of::<Cell>() * usize::from(self.cols);

        // A page can't hold more than u16::MAX rows, so cap the count here.
        let mut rows = ((total_size - meta_size) / bytes_per_row).min(usize::from(u16::MAX));

        // The cell array is aligned to a cache line, so the padding between
        // the row headers and the cells depends on the row count. Trim rows
        // until the layout fits.
        let mut fitted = self;
        while rows > 0 {
            fitted.rows = rows as u16;
            if Page::layout(fitted).total_size <= total_size {
                return Some(fitted);
            }
            rows -= 1;
        }

        None
    }

    /// Computes the number of bytes available for the row headers and cells:
    /// the page size minus the metadata block.
    fn available_bytes_for_grid(self) -> usize {
        let total_size = Page::layout(self).total_size;
        let meta_size = Page::meta_layout(self).total_size;

        align_backward(total_size - meta_size, MetaLayout::ALIGNMENT)
    }
}

/// Errors adjusting a page capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapacityError {
    OutOfMemory,
}

/// Errors found by [`Page::verify_integrity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityError {
    ZeroRowCount,
    ZeroColCount,
    UnmarkedGraphemeRow,
    MissingGraphemeData,
    InvalidGraphemeCount,
    UnmarkedGraphemeCell,
    MissingStyle,
    UnmarkedStyleRow,
    MismatchedStyleRef,
    InvalidStyleCount,
    MissingHyperlinkData,
    MismatchedHyperlinkRef,
    UnmarkedHyperlinkCell,
    UnmarkedHyperlinkRow,
    InvalidSpacerTailLocation,
    InvalidSpacerHeadLocation,
    UnwrappedSpacerHead,
    BlankRowHasContent,
}

/// Errors creating a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageError {
    /// The backing allocation could not be obtained.
    OutOfMemory,
}

/// Errors inserting a hyperlink into a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertHyperlinkError {
    /// The page's string allocator is full.
    StringsOutOfMemory,

    /// The page's hyperlink set is full.
    SetOutOfMemory,

    /// The page's hyperlink set needs to be rehashed.
    SetNeedsRehash,
}

/// Errors setting graphemes on a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphemeError {
    /// The page's grapheme allocator is full.
    GraphemeAllocOutOfMemory,

    /// The page's grapheme map is full.
    GraphemeMapOutOfMemory,
}

/// Errors cloning rows from another page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneFromError {
    StyleSetOutOfMemory,
    StyleSetNeedsRehash,
    StringAllocOutOfMemory,
    HyperlinkSetOutOfMemory,
    HyperlinkSetNeedsRehash,
    HyperlinkMapOutOfMemory,
    GraphemeAllocOutOfMemory,
    GraphemeMapOutOfMemory,
}

impl CloneFromError {
    const fn from_add(err: super::ref_counted_set::AddError) -> Self {
        match err {
            super::ref_counted_set::AddError::OutOfMemory => Self::StyleSetOutOfMemory,
            super::ref_counted_set::AddError::NeedsRehash => Self::StyleSetNeedsRehash,
        }
    }

    const fn from_hyperlink_add(err: super::ref_counted_set::AddError) -> Self {
        match err {
            super::ref_counted_set::AddError::OutOfMemory => Self::HyperlinkSetOutOfMemory,
            super::ref_counted_set::AddError::NeedsRehash => Self::HyperlinkSetNeedsRehash,
        }
    }
}

impl From<GraphemeError> for CloneFromError {
    fn from(err: GraphemeError) -> Self {
        match err {
            GraphemeError::GraphemeAllocOutOfMemory => Self::GraphemeAllocOutOfMemory,
            GraphemeError::GraphemeMapOutOfMemory => Self::GraphemeMapOutOfMemory,
        }
    }
}

/// A bitset over every possible cell-count ID (styles and hyperlinks).
struct IdBitSet {
    // `CellCountInt` is u16, so there are 65,536 possible IDs.
    words: [u64; 1024],
}

impl IdBitSet {
    const fn new() -> Self {
        Self { words: [0; 1024] }
    }

    const fn set(&mut self, id: u16) {
        let id = id as usize;
        self.words[id / 64] |= 1 << (id % 64);
    }

    const fn is_set(&self, id: u16) -> bool {
        let id = id as usize;
        self.words[id / 64] & (1 << (id % 64)) != 0
    }

    fn clear(&mut self) {
        self.words.fill(0);
    }

    fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }
}

/// The standard capacity for a page without special requirements.
pub const STD_CAPACITY: Capacity = Capacity {
    cols: 215,
    rows: 215,
    styles: 128,
    hyperlink_bytes: HYPERLINK_BYTES_DEFAULT as u16,
    hyperlink_cells: HYPERLINK_CELLS_DEFAULT as u16,
    grapheme_bytes: if cfg!(test) { 512 } else { 8192 },
    string_bytes: STRING_BYTES_DEFAULT as u32,
};

/// A page represents a specific section of the terminal screen.
///
/// A page is a fully self-contained unit that can be copied or serialized.
/// It is always backed by one contiguous, zero-filled block that is aligned
/// to a page boundary and a multiple of the page size.
pub struct Page {
    /// The backing memory for the page.
    pub memory: *mut u8,

    /// The array of rows in the page, in row order.
    pub rows: Offset<Row>,

    /// The array of cells. Cells are not in row order; use a row's `cells`
    /// offset to find its columns.
    pub cells: Offset<Cell>,

    /// True when an operation dirtied all rows in the page.
    pub dirty: bool,

    /// The string allocator for shared UTF-8 encoded strings.
    pub string_alloc: StringAlloc,

    /// The multi-codepoint grapheme data.
    pub grapheme_alloc: GraphemeAlloc,

    /// The mapping of cell offset to grapheme data.
    pub grapheme_map: GraphemeMap,

    /// The available set of styles in use on this page.
    pub styles: style::Set,

    /// Maps cell offsets to hyperlink IDs.
    pub hyperlink_map: hyperlink::Map,

    /// The ref-counted hyperlinks referenced by the map.
    pub hyperlink_set: hyperlink::Set,

    /// The current dimensions of the page.
    pub size: Size,

    /// The capacity of this page.
    pub capacity: Capacity,

    /// Whether this page owns its backing allocation.
    ///
    /// Pages over caller-provided buffers, including pool items owned by
    /// [`super::pagelist::MemoryPool`], must never free their backing memory
    /// through [`Page::deinit`].
    owned: bool,
}

impl Page {
    /// The memory layout for a page given its capacity.
    pub fn layout(cap: Capacity) -> Layout {
        let meta = MetaLayout::init(cap);

        let rows_count = usize::from(cap.rows);
        let rows_start = 0;
        let rows_end = rows_start + rows_count * std::mem::size_of::<Row>();

        let cells_count = usize::from(cap.cols) * usize::from(cap.rows);
        let cells_start = align_forward(rows_end, CELLS_ALIGN);
        let cells_end = cells_start + cells_count * std::mem::size_of::<Cell>();

        let meta_start = align_forward(cells_end, MetaLayout::ALIGNMENT);
        let meta_end = meta_start + meta.total_size;

        let total_size = align_forward(meta_end, PAGE_SIZE_MIN);

        Layout {
            total_size,
            rows_start,
            rows_size: rows_end - rows_start,
            cells_start,
            cells_size: cells_end - cells_start,
            styles_start: meta_start + meta.styles_start,
            styles_layout: meta.styles_layout,
            grapheme_alloc_start: meta_start + meta.grapheme_alloc_start,
            grapheme_alloc_layout: meta.grapheme_alloc_layout,
            grapheme_map_start: meta_start + meta.grapheme_map_start,
            grapheme_map_layout: meta.grapheme_map_layout,
            string_alloc_start: meta_start + meta.string_alloc_start,
            string_alloc_layout: meta.string_alloc_layout,
            hyperlink_map_start: meta_start + meta.hyperlink_map_start,
            hyperlink_map_layout: meta.hyperlink_map_layout,
            hyperlink_set_start: meta_start + meta.hyperlink_set_start,
            hyperlink_set_layout: meta.hyperlink_set_layout,
            capacity: cap,
        }
    }

    /// The layout of everything that isn't the grid, such as styles,
    /// graphemes, strings, and hyperlinks.
    pub fn meta_layout(cap: Capacity) -> MetaLayout {
        MetaLayout::init(cap)
    }

    /// Allocate a page and initialize it to its full capacity.
    ///
    /// The backing memory comes from [`PageAlloc`] and is zero-filled, which
    /// is the empty state for every member of the page.
    pub fn init(cap: Capacity) -> Result<Self, PageError> {
        assert!(cap.rows > 0, "a page must have at least one row");

        let l = Self::layout(cap);
        assert!(l.total_size.is_multiple_of(PAGE_SIZE_MIN));

        let memory = PageAlloc::alloc(l.total_size, PAGE_SIZE_MIN).ok_or(PageError::OutOfMemory)?;

        // SAFETY: `memory` is a live, page-aligned, zero-filled allocation of
        // `l.total_size` bytes and ownership is transferred to the page.
        Ok(unsafe { Self::init_buf_owned(OffsetBuf::init(memory.as_ptr()), l) })
    }

    /// Initialize a page over caller-provided backing memory.
    ///
    /// The memory must be zero-filled and at least `l.total_size` bytes. The
    /// caller keeps ownership; [`Page::deinit`] is a no-op for the result.
    ///
    /// Only the row headers are written. Everything else starts from the
    /// zeroed memory: cells are blank when zero, and each metadata member
    /// treats zero as its empty state.
    ///
    /// # Safety
    ///
    /// `buf` must point to a live, zero-filled allocation that is at least
    /// `l.total_size` bytes and aligned to [`PAGE_SIZE_MIN`]. It must stay
    /// valid for the lifetime of the returned page and outlive it.
    pub unsafe fn init_buf(buf: OffsetBuf, l: Layout) -> Self {
        unsafe { Self::init_buf_with_ownership(buf, l, false) }
    }

    /// Initialize a page that takes ownership of the backing allocation.
    ///
    /// The caller must allocate `buf` with [`PageAlloc`] and align it to
    /// [`PAGE_SIZE_MIN`]. [`Page::deinit`] will free it.
    ///
    /// # Safety
    ///
    /// The same requirements as [`Page::init_buf`] apply, and `buf` must be a
    /// [`PageAlloc`] allocation that nothing else frees.
    pub(crate) unsafe fn init_buf_owned(buf: OffsetBuf, l: Layout) -> Self {
        unsafe { Self::init_buf_with_ownership(buf, l, true) }
    }

    unsafe fn init_buf_with_ownership(buf: OffsetBuf, l: Layout, owned: bool) -> Self {
        let cap = l.capacity;
        assert!(cap.rows > 0);

        let rows = buf.member::<Row>(l.rows_start);
        let cells = buf.member::<Cell>(l.cells_start);

        // Zeroed row headers have no cell offset, so initialize each one so
        // it points at its slice of the cell array.
        let rows_ptr = unsafe { rows.ptr(buf.base()) };
        let cells_ptr = unsafe { cells.ptr(buf.base()) };
        for y in 0..usize::from(cap.rows) {
            let start = y * usize::from(cap.cols);
            let mut row = Row::from_bits(0);
            // SAFETY: `start` is within the cell array because the layout
            // allocated `cols * rows` cells and `y < rows`.
            row.set_cells(get_offset(buf.base(), unsafe { cells_ptr.add(start) }));
            // SAFETY: `y < cap.rows`, and the layout reserved a row header for
            // every row.
            unsafe { rows_ptr.add(y).write(row) };
        }

        Self {
            memory: buf.start(),
            rows,
            cells,
            dirty: false,
            string_alloc: unsafe {
                StringAlloc::init_assume_zeroed(
                    buf.add(l.string_alloc_start),
                    l.string_alloc_layout,
                )
            },
            grapheme_alloc: unsafe {
                GraphemeAlloc::init_assume_zeroed(
                    buf.add(l.grapheme_alloc_start),
                    l.grapheme_alloc_layout,
                )
            },
            grapheme_map: GraphemeMap::init_assume_zeroed(
                buf.add(l.grapheme_map_start),
                l.grapheme_map_layout,
            ),
            styles: style::Set::init_assume_zeroed(
                buf.add(l.styles_start),
                l.styles_layout,
                style::SetContext,
            ),
            hyperlink_map: hyperlink::Map::init_assume_zeroed(
                buf.add(l.hyperlink_map_start),
                l.hyperlink_map_layout,
            ),
            // The default context has no page pointer; operations that hash or
            // delete hyperlinks pass a context built for the call.
            hyperlink_set: hyperlink::Set::init_assume_zeroed(
                buf.add(l.hyperlink_set_start),
                l.hyperlink_set_layout,
                hyperlink::SetContext::default(),
            ),
            size: Size {
                cols: cap.cols,
                rows: cap.rows,
            },
            capacity: cap,
            owned,
        }
    }

    /// Free the backing memory of a page created with [`Page::init`].
    ///
    /// This also runs from [`Drop`] and is idempotent. Pages created over
    /// caller-provided memory are left untouched.
    pub fn deinit(&mut self) {
        if !self.owned || self.memory.is_null() {
            return;
        }
        self.owned = false;
        let size = Self::layout(self.capacity).total_size;
        let ptr = std::ptr::NonNull::new(self.memory).expect("page has no backing memory");
        // SAFETY: a page from `init` owns exactly one `PageAlloc` block of
        // this size at this alignment. `init_buf` pages must not be deinit'd.
        unsafe { PageAlloc::free(ptr, size, PAGE_SIZE_MIN) };
        self.memory = std::ptr::null_mut();
    }

    /// Reinitialize the page with the same capacity, zeroing all contents.
    pub fn reinit(&mut self) {
        let l = Self::layout(self.capacity);
        let memory = self.backing();
        assert!((memory as usize).is_multiple_of(PAGE_SIZE_MIN));
        let owned = self.owned;

        // Zero the whole page; this is the empty state for every member.
        // SAFETY: `memory` is a live allocation of `l.total_size` bytes.
        unsafe { std::ptr::write_bytes(memory, 0, l.total_size) };

        // SAFETY: memory is zero-filled and remains owned by this page.
        // `ptr::write` avoids dropping the old value (and freeing `memory`)
        // before the replacement takes ownership of the same allocation.
        unsafe {
            std::ptr::write(
                self,
                Self::init_buf_with_ownership(OffsetBuf::init(memory), l, owned),
            );
        }
    }

    /// The backing allocation, checked to still be live.
    fn backing(&self) -> *mut u8 {
        assert!(!self.memory.is_null(), "page has no backing memory");
        self.memory
    }

    /// Clone the page into newly allocated backing memory.
    ///
    /// The result owns its memory and must be freed with [`Page::deinit`].
    pub fn duplicate(&self) -> Result<Self, PageError> {
        let size = Self::layout(self.capacity).total_size;
        let memory = PageAlloc::alloc(size, PAGE_SIZE_MIN).ok_or(PageError::OutOfMemory)?;

        // SAFETY: the allocation is large enough and page-aligned, and the
        // duplicate takes ownership of it.
        Ok(unsafe { self.clone_buf_owned(memory.as_ptr()) })
    }

    /// Clone the page's contents into caller-provided backing memory.
    ///
    /// This is a linear copy: every member is stored as an offset from the
    /// page base, so the copy is fully self-contained. The caller owns `buf`;
    /// [`Page::deinit`] is a no-op for the result.
    ///
    /// # Safety
    ///
    /// `buf` must point to at least `Page::layout(self.capacity).total_size`
    /// writable bytes aligned to [`PAGE_SIZE_MIN`].
    pub unsafe fn clone_buf(&self, buf: *mut u8) -> Self {
        unsafe { self.clone_buf_with_ownership(buf, false) }
    }

    /// Clone the page into a [`PageAlloc`] allocation this page will free.
    ///
    /// # Safety
    ///
    /// Same as [`Page::clone_buf`], and `buf` must be a [`PageAlloc`]
    /// allocation that nothing else frees.
    pub(super) unsafe fn clone_buf_owned(&self, buf: *mut u8) -> Self {
        unsafe { self.clone_buf_with_ownership(buf, true) }
    }

    unsafe fn clone_buf_with_ownership(&self, buf: *mut u8, owned: bool) -> Self {
        let size = Self::layout(self.capacity).total_size;
        // SAFETY: guaranteed by the caller; source and destination are
        // distinct pages.
        unsafe { std::ptr::copy_nonoverlapping(self.backing(), buf, size) };

        Self {
            memory: buf,
            rows: self.rows,
            cells: self.cells,
            dirty: self.dirty,
            string_alloc: self.string_alloc,
            grapheme_alloc: self.grapheme_alloc,
            grapheme_map: self.grapheme_map,
            styles: self.styles,
            hyperlink_map: self.hyperlink_map,
            hyperlink_set: self.hyperlink_set,
            size: self.size,
            capacity: self.capacity,
            owned,
        }
    }

    /// Return the smallest `Capacity.hyperlink_bytes` whose set can store
    /// `unique` distinct hyperlinks.
    pub fn hyperlink_bytes_for_count(unique: usize) -> usize {
        hyperlink::Set::capacity_for_count(unique) * hyperlink::SET_ITEM_SIZE
    }

    /// Compute the exact capacity needed to store a range of rows.
    ///
    /// The returned capacity has this page's column count and `y_end -
    /// y_start` rows, and is at most this page's capacity.
    ///
    /// # Safety
    ///
    /// `y_start < y_end <= self.size.rows`.
    pub unsafe fn exact_row_capacity(&self, y_start: usize, y_end: usize) -> Capacity {
        assert!(y_start < y_end);
        assert!(y_end <= usize::from(self.size.rows));

        let mut ids = IdBitSet::new();
        let mut grapheme_bytes = 0;
        let mut string_bytes = 0;

        // First pass: styles and grapheme bytes.
        for y in y_start..y_end {
            // SAFETY: `y` is in bounds.
            let cells = unsafe { self.get_cells(self.get_row(y)) };
            for cell in cells {
                if cell.style_id() != style::DEFAULT_ID {
                    ids.set(cell.style_id());
                }

                if cell.has_grapheme()
                    && let Some(cps) = unsafe { self.lookup_grapheme(cell) }
                {
                    grapheme_bytes += GraphemeAlloc::bytes_required::<u32>(cps.len());
                }
            }
        }
        let styles_cap = style::Set::capacity_for_count(ids.count());

        // Second pass: hyperlinks and string bytes.
        ids.clear();
        let mut hyperlink_cells = 0usize;
        for y in y_start..y_end {
            // SAFETY: `y` is in bounds.
            let cells = unsafe { self.get_cells(self.get_row(y)) };
            for cell in cells {
                if !cell.is_hyperlink() {
                    continue;
                }
                hyperlink_cells += 1;

                let Some(id) = (unsafe { self.lookup_hyperlink(cell) }) else {
                    continue;
                };
                if ids.is_set(id) {
                    continue;
                }
                ids.set(id);

                // SAFETY: `id` is live in this page's hyperlink set.
                let entry = unsafe { self.hyperlink_set.get(self.memory, id) };
                string_bytes += StringAlloc::bytes_required::<u8>(entry.uri.len);
                if let hyperlink::PageEntryId::Explicit(slice) = entry.id {
                    string_bytes += StringAlloc::bytes_required::<u8>(slice.len);
                }
            }
        }

        let hyperlink_bytes = Self::hyperlink_bytes_for_count(ids.count());

        // Every cast is safe because the result cannot exceed this page's
        // capacity. The linked cell count is clamped because the map rounds
        // its slot count up; the rounding still leaves room for the clamped
        // count.
        Capacity {
            cols: self.size.cols,
            rows: u16::try_from(y_end - y_start).expect("exact row capacity overflow"),
            styles: u16::try_from(styles_cap).expect("exact row capacity overflow"),
            hyperlink_bytes: u16::try_from(hyperlink_bytes).expect("exact row capacity overflow"),
            hyperlink_cells: hyperlink_cells.min(usize::from(u16::MAX)) as u16,
            grapheme_bytes: u32::try_from(grapheme_bytes).expect("exact row capacity overflow"),
            string_bytes: u32::try_from(string_bytes).expect("exact row capacity overflow"),
        }
    }

    /// Clone the contents of another page into this page.
    ///
    /// The capacities may differ, but the requested rows must fit. The
    /// column count is this page's: extra source columns are truncated and
    /// missing columns stay zero. `other` must be a different page.
    pub fn clone_from(
        &mut self,
        other: &Self,
        y_start: usize,
        y_end: usize,
    ) -> Result<(), CloneFromError> {
        assert!(!std::ptr::eq(self, other));
        assert!(y_start <= y_end);
        assert!(y_end <= usize::from(other.size.rows));
        assert!(y_end - y_start <= usize::from(self.size.rows));

        for i in 0..(y_end - y_start) {
            self.clone_row_from(other, i, y_start + i)?;
        }

        Ok(())
    }

    /// Clone row `src_y` from another page into row `dst_y`.
    ///
    /// `other` must be a different page.
    pub fn clone_row_from(
        &mut self,
        other: &Self,
        dst_y: usize,
        src_y: usize,
    ) -> Result<(), CloneFromError> {
        self.clone_partial_row_from(other, dst_y, src_y, 0, usize::from(self.size.cols))
    }

    /// Clone part of a row from another page into this page.
    ///
    /// Rows outside the copied range keep their existing metadata. If the
    /// copy is partial, the destination row's wrap, grapheme, hyperlink, and
    /// styled flags are preserved, `blank` is set only if both parts were
    /// blank, and `dirty` is the union of both rows.
    ///
    /// `other` must be a different page.
    pub fn clone_partial_row_from(
        &mut self,
        other: &Self,
        dst_y: usize,
        src_y: usize,
        x_start: usize,
        x_end_req: usize,
    ) -> Result<(), CloneFromError> {
        assert!(!std::ptr::eq(self, other));
        let cell_len = usize::from(self.size.cols.min(other.size.cols));
        let x_end = x_end_req.min(cell_len);
        assert!(x_start <= x_end);

        let len = x_end - x_start;
        let dst_row = self.get_row(dst_y);
        let src_row = other.get_row(src_y).cast_const();

        // SAFETY: the rows belong to their pages and the range is in bounds.
        let src_cells = unsafe { (*src_row).cells().ptr(other.memory).add(x_start) };
        let dst_cells = unsafe { (*dst_row).cells().ptr(self.memory).add(x_start) };
        let dst_cells_offset = unsafe { (*dst_row).cells() };
        let src_managed = unsafe { (*src_row).managed_memory() };

        // Release the destination's managed storage in the copied range.
        if unsafe { (*dst_row).managed_memory() } {
            unsafe {
                self.clear_cells(dst_row, x_start, x_end, Cell::default());
            }
        }

        // Copy row metadata, keeping our cells offset.
        // SAFETY: the row pointers are valid.
        let mut copy = unsafe { *src_row };
        let partial = len < usize::from(self.size.cols);
        if partial {
            // SAFETY: the row pointers are valid.
            unsafe {
                copy.set_wrap((*dst_row).wrap());
                copy.set_wrap_continuation((*dst_row).wrap_continuation());
                copy.set_grapheme((*dst_row).grapheme());
                copy.set_hyperlink((*dst_row).hyperlink());
                copy.set_styled((*dst_row).styled());
                copy.set_blank((*dst_row).blank() && (*src_row).blank());
                copy.set_dirty(copy.dirty() || (*dst_row).dirty());
            }
        }
        copy.set_cells(dst_cells_offset);
        unsafe { dst_row.write(copy) };

        if !src_managed {
            // SAFETY: the source row claims no managed memory, so a plain
            // copy is enough.
            unsafe { std::ptr::copy(src_cells, dst_cells, len) };
        } else {
            for i in 0..len {
                // SAFETY: `i < len` and both ranges are in bounds.
                let s = unsafe { src_cells.add(i) };
                let d = unsafe { dst_cells.add(i) };
                unsafe { *d = *s };

                // Reset managed-memory markers so a later error leaves the
                // cells in a consistent state.
                unsafe {
                    (*d).set_hyperlink(false);
                    (*d).set_style_id(style::DEFAULT_ID);
                    if (*d).content_tag() == ContentTag::CodepointGrapheme {
                        (*d).set_content_tag(ContentTag::Codepoint);
                    }
                }

                if unsafe { (*s).has_grapheme() } {
                    let mut buf = [0u32; GRAPHEME_MAX_LEN];
                    // SAFETY: the source cell has grapheme data.
                    let cps =
                        unsafe { other.lookup_grapheme_raw(s) }.expect("missing grapheme data");
                    debug_assert!(cps.len() <= GRAPHEME_MAX_LEN);
                    buf[..cps.len()].copy_from_slice(cps);

                    unsafe {
                        self.set_graphemes(dst_row, d, &buf[..cps.len()])
                            .map_err(CloneFromError::from)?;
                    }
                }

                if unsafe { (*s).is_hyperlink() } {
                    // SAFETY: the source cell has a hyperlink.
                    let id = unsafe { other.lookup_hyperlink(s) }.expect("missing hyperlink ID");
                    if self.hyperlink_count() >= self.hyperlink_capacity() {
                        return Err(CloneFromError::HyperlinkMapOutOfMemory);
                    }

                    // SAFETY: `id` is live in the other page's set.
                    let other_link = unsafe { *other.hyperlink_set.get(other.memory, id) };

                    let dst_id = if let Some(existing) = unsafe {
                        self.hyperlink_set.lookup_context(
                            self.memory,
                            &other_link,
                            hyperlink::SetContext {
                                memory: self.memory,
                                string_alloc: Some(&mut self.string_alloc as *mut _),
                                src_memory: Some(other.memory),
                            },
                        )
                    } {
                        // SAFETY: the existing ID is live.
                        unsafe { self.hyperlink_set.use_ref(self.memory, existing) };
                        existing
                    } else {
                        let dst_link = other_link
                            .dupe(other, self)
                            .map_err(|_| CloneFromError::StringAllocOutOfMemory)?;

                        let added = unsafe {
                            self.hyperlink_set.add_with_id_context(
                                self.memory,
                                dst_link,
                                id,
                                hyperlink::SetContext {
                                    memory: self.memory,
                                    string_alloc: Some(&mut self.string_alloc as *mut _),
                                    src_memory: None,
                                },
                            )
                        };

                        match added {
                            Ok(added) => added.unwrap_or(id),
                            Err(err) => {
                                dst_link.free(self);
                                return Err(CloneFromError::from_hyperlink_add(err));
                            }
                        }
                    };

                    unsafe {
                        self.set_hyperlink(dst_row, d, dst_id)
                            .map_err(|_| CloneFromError::HyperlinkMapOutOfMemory)?;
                    }
                }

                let src_style = unsafe { (*s).style_id() };
                if src_style != style::DEFAULT_ID {
                    unsafe { (*dst_row).set_styled(true) };

                    // SAFETY: `src_style` is live in the other page's set.
                    let other_style = unsafe { *other.styles.get(other.memory, src_style) };
                    let dst_style = match unsafe {
                        self.styles.add_with_id(self.memory, other_style, src_style)
                    } {
                        Ok(id) => id.unwrap_or(src_style),
                        Err(err) => return Err(CloneFromError::from_add(err)),
                    };
                    unsafe { (*d).set_style_id(dst_style) };
                }
            }
        }

        // Growing columns can leave a spacer head at the end of the source
        // row without its wide character. Only inspect the last copied cell,
        // and only when the copy actually reaches the end of the source row:
        // indexing from `other.cols` ignores `x_start` and can run past this
        // page's row when the copy starts mid-row.
        let src_cols = usize::from(other.size.cols);
        if len > 0 && x_end == src_cols && usize::from(self.size.cols) > src_cols {
            let last = unsafe { dst_cells.add(len - 1) };
            if unsafe { (*last).wide() } == Wide::SpacerHead {
                unsafe { (*last).set_wide(Wide::Narrow) };
            }
        }

        Ok(())
    }

    /// Get a single row. `y` must be a valid row.
    pub fn get_row(&self, y: usize) -> *mut Row {
        assert!(y < usize::from(self.size.rows));
        // SAFETY: `y` is in bounds and the layout reserved a row per row.
        unsafe { self.rows.ptr(self.backing()).add(y) }
    }

    pub(crate) fn rows_at(&self, start: usize, len: usize) -> &[Row] {
        let rows = usize::from(self.size.rows);
        assert!(start <= rows && len <= rows - start);
        // SAFETY: the checked range is inside the initialized row table.
        unsafe { std::slice::from_raw_parts(self.rows.ptr(self.backing()).add(start), len) }
    }

    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "writes to the page's backing memory"
    )]
    pub(crate) fn clear_row_dirty(&mut self, y: usize) {
        let row = self.get_row(y);
        // SAFETY: the index was checked and the page is exclusively borrowed.
        unsafe { (*row).set_dirty(false) };
    }

    /// Reset row `y` to an empty row.
    pub(crate) fn reset_row_at(&mut self, y: usize) {
        let row = self.get_row(y);
        // SAFETY: the index was checked and the page is exclusively borrowed.
        unsafe { self.reset_row(row) };
    }

    /// The rows in `start..start + len` as one mutable slice.
    pub(crate) fn rows_mut_at(&mut self, start: usize, len: usize) -> &mut [Row] {
        let rows = usize::from(self.size.rows);
        assert!(start <= rows && len <= rows - start);
        // SAFETY: the checked range is inside the initialized row table and
        // `&mut self` gives exclusive access to it.
        unsafe { std::slice::from_raw_parts_mut(self.rows.ptr(self.backing()).add(start), len) }
    }

    /// Get the cells for a row.
    ///
    /// # Safety
    ///
    /// `row` must be a row of this page.
    pub unsafe fn get_cells(&self, row: *const Row) -> &[Cell] {
        // SAFETY: guaranteed by the caller; the row stores an offset into
        // this page's cell array.
        let cells = unsafe { (*row).cells().ptr(self.memory) };
        unsafe { std::slice::from_raw_parts(cells, usize::from(self.size.cols)) }
    }

    /// Get the cells for row `y`.
    ///
    /// Safe counterpart to [`Self::get_cells`] when only the row index is
    /// known. `y` is bounds-checked by [`Self::get_row`].
    pub fn get_cells_at(&self, y: usize) -> &[Cell] {
        let row = self.get_row(y);
        // SAFETY: `row` belongs to this page.
        unsafe { self.get_cells(row) }
    }

    /// Get mutable cells for row `y`.
    ///
    /// The row table and the cell array are disjoint regions of the page
    /// allocation, so this cannot alias the row metadata. `&mut self` provides
    /// exclusive access to every cell in the row.
    pub fn cells_mut(&mut self, y: usize) -> &mut [Cell] {
        let (cells, len) = self.cells_ptr_mut(y);
        // SAFETY: the pointer is valid for `len` initialized cells in this
        // page's allocation and `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(cells, len) }
    }

    /// Get row `y`'s cells as a raw pointer and length.
    ///
    /// The pointer is derived from the page allocation and stays valid while
    /// the page is alive. Unlike [`Self::cells_mut`] it holds no borrow, so a
    /// caller can mutate cells while also using the page's side tables (style
    /// and hyperlink sets live in disjoint parts of the same allocation).
    pub fn cells_ptr_mut(&mut self, y: usize) -> (*mut Cell, usize) {
        assert!(y < usize::from(self.size.rows));
        let memory = self.backing();
        let cols = usize::from(self.size.cols);
        // SAFETY: `y` is in bounds and the row's cell offset points at `cols`
        // initialized cells inside this page's allocation.
        let row = unsafe { self.rows.ptr(memory).add(y) };
        let cells = unsafe { (*row).cells().ptr(memory) };
        (cells, cols)
    }

    /// Get the row and cell at `x`/`y` within this page.
    pub fn get_row_and_cell(&self, x: usize, y: usize) -> RowAndCell {
        assert!(y < usize::from(self.size.rows));
        assert!(x < usize::from(self.size.cols));

        let row = self.get_row(y);
        // SAFETY: `row` belongs to this page and `x` is in bounds.
        let cell = unsafe { (*row).cells().ptr(self.backing()).add(x) };
        RowAndCell { row, cell }
    }

    /// Store `bytes` in this page's string allocator.
    ///
    /// Returns `None` if the allocator is full.
    fn alloc_string(&mut self, bytes: &[u8]) -> Option<OffsetSlice<u8>> {
        if bytes.is_empty() {
            return Some(OffsetSlice::default());
        }

        // SAFETY: the allocator was initialized over this page's memory and
        // the returned slice covers freshly allocated chunks.
        let buf = unsafe {
            self.string_alloc
                .alloc::<u8>(self.memory, bytes.len())
                .ok()?
        };
        buf.copy_from_slice(bytes);
        Some(OffsetSlice::new(
            get_offset(self.memory, buf.as_ptr()),
            buf.len(),
        ))
    }

    /// Free a slice previously returned by [`Page::alloc_string`].
    fn free_string(&mut self, slice: OffsetSlice<u8>) {
        if slice.len == 0 {
            return;
        }

        // SAFETY: `slice` was allocated from this page's string allocator.
        let bytes = unsafe { slice.slice(self.memory) };
        unsafe { self.string_alloc.free(self.memory, bytes) };
    }

    /// Convert a hyperlink into a page entry and return its ID.
    ///
    /// The strings are copied into the page's string allocator. Releasing the
    /// ID from the hyperlink set eventually frees them.
    pub fn insert_hyperlink(
        &mut self,
        link: &hyperlink::Hyperlink,
    ) -> Result<hyperlink::Id, InsertHyperlinkError> {
        let uri = self
            .alloc_string(&link.uri)
            .ok_or(InsertHyperlinkError::StringsOutOfMemory)?;

        let page_id = match &link.id {
            hyperlink::HyperlinkId::Implicit(id) => hyperlink::PageEntryId::Implicit(*id),
            hyperlink::HyperlinkId::Explicit(id) => match self.alloc_string(id) {
                Some(slice) => hyperlink::PageEntryId::Explicit(slice),
                None => {
                    self.free_string(uri);
                    return Err(InsertHyperlinkError::StringsOutOfMemory);
                }
            },
        };

        let entry = hyperlink::PageEntry { id: page_id, uri };
        let context = hyperlink::SetContext {
            memory: self.memory,
            string_alloc: Some(&mut self.string_alloc as *mut _),
            src_memory: None,
        };

        // SAFETY: both the set and the strings live in this page's memory.
        match unsafe { self.hyperlink_set.add_context(self.memory, entry, context) } {
            Ok(id) => Ok(id),
            Err(err) => {
                // The set did not take ownership of the strings.
                self.free_string(uri);
                if let hyperlink::PageEntryId::Explicit(slice) = page_id {
                    self.free_string(slice);
                }

                Err(match err {
                    super::ref_counted_set::AddError::OutOfMemory => {
                        InsertHyperlinkError::SetOutOfMemory
                    }
                    super::ref_counted_set::AddError::NeedsRehash => {
                        InsertHyperlinkError::SetNeedsRehash
                    }
                })
            }
        }
    }

    /// Set the hyperlink for a cell, releasing any previous one.
    ///
    /// This does not increment the reference count for `id`; the caller must
    /// have acquired a reference with the hyperlink set.
    ///
    /// # Safety
    ///
    /// `row` and `cell` must belong to this page.
    pub unsafe fn set_hyperlink(
        &mut self,
        row: *mut Row,
        cell: *mut Cell,
        id: hyperlink::Id,
    ) -> Result<(), super::hash_map::MapError> {
        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
        let gop = map.get_or_put(cell_offset)?;

        if gop.found_existing {
            // SAFETY: the entry was inserted by a previous `set_hyperlink`.
            let old = unsafe { *gop.value_ptr };
            // SAFETY: the old entry held one reference from that call.
            unsafe { self.hyperlink_set.release(self.memory, old) };

            if old == id {
                // The cell flag can be clear even though the map entry exists
                // (see `Terminal::print`), but the row flag must be set.
                debug_assert!(unsafe { (*row).hyperlink() });
                unsafe { (*cell).set_hyperlink(true) };
                return Ok(());
            }
        }

        // SAFETY: the slot is valid for writes; `get_or_put` leaves the value
        // uninitialized only when the key was newly inserted.
        unsafe {
            gop.value_ptr.write(id);
            (*cell).set_hyperlink(true);
            (*row).set_hyperlink(true);
        }
        Ok(())
    }

    /// The hyperlink ID for a cell, if it has one.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page.
    pub unsafe fn lookup_hyperlink(&self, cell: *const Cell) -> Option<hyperlink::Id> {
        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
        map.get(&cell_offset)
    }

    /// Resolve a cell and its OSC 8 URI while the owning page is borrowed.
    pub(crate) fn hyperlink_at(&self, x: usize, y: usize) -> Option<(hyperlink::PageEntry, &str)> {
        let rac = self.get_row_and_cell(x, y);
        // SAFETY: the cell belongs to this page and its interned entry and
        // string are backed by the same page for the duration of this borrow.
        unsafe {
            let id = self.lookup_hyperlink(rac.cell)?;
            let entry = *self.hyperlink_set.get(self.memory, id);
            Some((
                entry,
                std::str::from_utf8(entry.uri.slice(self.memory)).ok()?,
            ))
        }
    }

    /// Clear the hyperlink from a cell.
    ///
    /// Call [`Page::update_row_hyperlink_flag`] after clearing the last
    /// hyperlink in a row.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page.
    pub unsafe fn clear_hyperlink(&mut self, cell: *mut Cell) {
        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
        let Some(entry) = map.get_entry(&cell_offset) else {
            return;
        };

        // SAFETY: the entry holds one reference from `set_hyperlink`.
        unsafe { self.hyperlink_set.release(self.memory, *entry.value_ptr) };
        map.remove_by_ptr(entry.key_ptr);
        unsafe { (*cell).set_hyperlink(false) };
    }

    /// Clear the row's hyperlink flag if none of its cells has a hyperlink.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page.
    pub unsafe fn update_row_hyperlink_flag(&mut self, row: *mut Row) {
        // SAFETY: guaranteed by the caller.
        let cells = unsafe { self.get_cells(row) };
        if cells.iter().any(|cell| cell.is_hyperlink()) {
            return;
        }
        unsafe { (*row).set_hyperlink(false) };
    }

    /// Clear the row's styled flag if none of its cells is styled.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page.
    pub unsafe fn update_row_styled_flag(&mut self, row: *mut Row) {
        let style_mask = Mask::<Cell, 4>::new(Cell::MASK_STYLE_ID);
        let unstyled = {
            // SAFETY: guaranteed by the caller.
            let cells = unsafe { self.get_cells(row) };
            style_mask.eql_end(cells, 0, 0) == cells.len()
        };
        if unstyled {
            unsafe { (*row).set_styled(false) };
        }
    }

    /// Clear a range of cells in a row and release their managed storage.
    ///
    /// `blank` replaces each cell. Passing an all-zero cell blanks the range;
    /// an empty range or an already-blank row with a zero blank cell is a
    /// no-op.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page and `left <= end <= size.cols`.
    pub unsafe fn clear_cells(&mut self, row: *mut Row, left: usize, end: usize, blank: Cell) {
        assert!(left <= end && end <= usize::from(self.size.cols));
        let blank_zero = blank.is_zero();
        let len = end - left;
        let full_row = len == usize::from(self.size.cols);

        // SAFETY: guaranteed by the caller.
        if len == 0 || (blank_zero && unsafe { (*row).blank() }) {
            return;
        }

        // SAFETY: the row's cell offset is valid for `size.cols` cells.
        let cells = unsafe { (*row).cells().ptr(self.memory).add(left) };

        // SAFETY: `row` belongs to this page and `cells` covers `len` cells.
        if unsafe { (*row).managed_memory() } {
            unsafe { self.release_cells(row, cells, len, full_row) };
        }

        if full_row {
            unsafe { (*row).set_kitty_virtual_placeholder(false) };
        }

        // SAFETY: `cells` points at `len` writable cells.
        unsafe { std::slice::from_raw_parts_mut(cells, len) }.fill(blank);

        // SAFETY: `row` belongs to this page.
        unsafe {
            if full_row {
                (*row).set_blank(blank_zero);
            } else if !blank_zero {
                (*row).set_blank(false);
            }
        }
    }

    /// Release the graphemes, hyperlinks, and styles of `cells` and update the
    /// row's flags.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page and `cells` must point at `len` cells of
    /// that row.
    unsafe fn release_cells(
        &mut self,
        row: *mut Row,
        cells: *mut Cell,
        len: usize,
        full_row: bool,
    ) {
        // Clearing a grapheme or hyperlink also clears the cell's flag, so
        // the scans below see the cleared cells as empty.
        if unsafe { (*row).grapheme() } {
            for i in 0..len {
                // SAFETY: `i < len`.
                let cell = unsafe { cells.add(i) };
                if unsafe { (*cell).has_grapheme() } {
                    unsafe { self.clear_grapheme(cell) };
                }
            }
            unsafe {
                if full_row {
                    (*row).set_grapheme(false);
                } else {
                    self.update_row_grapheme_flag(row);
                }
            }
        }

        if unsafe { (*row).hyperlink() } {
            for i in 0..len {
                // SAFETY: `i < len`.
                let cell = unsafe { cells.add(i) };
                if unsafe { (*cell).is_hyperlink() } {
                    unsafe { self.clear_hyperlink(cell) };
                }
            }
            unsafe {
                if full_row {
                    (*row).set_hyperlink(false);
                } else {
                    self.update_row_hyperlink_flag(row);
                }
            }
        }

        if unsafe { (*row).styled() } {
            // Styled cells usually come in runs sharing one style, so release
            // each run with a single refcount update instead of per cell.
            let style_mask = Mask::<Cell, 4>::new(Cell::MASK_STYLE_ID);
            // SAFETY: `cells` is `len` initialized cells.
            let slice = unsafe { std::slice::from_raw_parts(cells, len) };
            let mut released = false;
            let mut i = 0;
            while i < len {
                let id = slice[i].style_id();
                let j = style_mask.eql_end(slice, i + 1, style_mask.pattern(slice[i]));
                if id != style::DEFAULT_ID {
                    // SAFETY: the set was initialized over this page's memory.
                    unsafe {
                        self.styles.release_multiple(
                            self.memory,
                            id,
                            (j - i) as super::size::CellCountInt,
                        );
                    }
                    released = true;
                }
                i = j;
            }

            // The cleared cells keep their style IDs until the fill, so a
            // scan would see the released styles and keep the flag set. Skip
            // it then; a later clear of unstyled cells clears the flag.
            unsafe {
                if full_row {
                    (*row).set_styled(false);
                } else if !released {
                    self.update_row_styled_flag(row);
                }
            }
        }
    }

    /// Reset a row to its default state, reclaiming managed storage.
    ///
    /// Use this instead of [`Page::clear_cells`] whenever a row's storage is
    /// recycled: clearing cells alone leaves row metadata such as the wrap
    /// state and semantic prompt behind.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page.
    pub unsafe fn reset_row(&mut self, row: *mut Row) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            self.clear_cells(row, 0, usize::from(self.size.cols), Cell::default());
        }

        let cells = unsafe { (*row).cells() };
        debug_assert!(!unsafe { (*row).managed_memory() });

        // Preserve only the cell offset, and mark the row blank and dirty.
        let mut fresh = Row::from_bits(0);
        fresh.set_cells(cells);
        fresh.set_blank(true);
        fresh.set_dirty(true);
        unsafe { row.write(fresh) };
    }

    /// Move a range of cells from one row to another, blanking the source.
    ///
    /// This is a move, so it never allocates and cannot fail. The destination
    /// range is cleared first, releasing its managed storage.
    ///
    /// # Safety
    ///
    /// Both rows must belong to this page and the ranges must be in bounds.
    pub unsafe fn move_cells(
        &mut self,
        src_row: *mut Row,
        src_left: usize,
        dst_row: *mut Row,
        dst_left: usize,
        len: usize,
    ) {
        // SAFETY: guaranteed by the caller.
        let src = unsafe { (*src_row).cells().ptr(self.memory).add(src_left) };
        let dst = unsafe { (*dst_row).cells().ptr(self.memory).add(dst_left) };

        // Clear the destination first, releasing its managed storage.
        unsafe {
            self.clear_cells(dst_row, dst_left, dst_left + len, Cell::default());
        }

        // The source cells may have content.
        unsafe { (*dst_row).set_blank(false) };

        if !unsafe { (*src_row).managed_memory() } {
            // No graphemes, hyperlinks, or styles: a plain copy is enough.
            // `copy` (memmove) also tolerates overlap; overlapping ranges have
            // unspecified contents because the destination is cleared first.
            unsafe { std::ptr::copy(src, dst, len) };
        } else {
            for i in 0..len {
                // SAFETY: `i < len` and both ranges are in bounds.
                let s = unsafe { src.add(i) };
                let d = unsafe { dst.add(i) };
                unsafe { *d = *s };

                if unsafe { (*s).has_grapheme() } {
                    unsafe {
                        // `move_grapheme` requires the tags to be in the
                        // intermediate state, and the caller updates them.
                        (*d).set_content_tag(ContentTag::Codepoint);
                        self.move_grapheme(s, d);
                        (*s).set_content_tag(ContentTag::Codepoint);
                        (*d).set_content_tag(ContentTag::CodepointGrapheme);
                        (*dst_row).set_grapheme(true);
                    }
                }

                if unsafe { (*s).is_hyperlink() } {
                    unsafe {
                        (*d).set_hyperlink(false);
                        self.move_hyperlink(s, d);
                        (*d).set_hyperlink(true);
                        (*dst_row).set_hyperlink(true);
                    }
                }
            }
        }

        // The destination row is styled if any copied cell is styled.
        if !unsafe { (*dst_row).styled() } {
            let mut styled = false;
            for i in 0..len {
                // SAFETY: `i < len`.
                if unsafe { (*dst.add(i)).style_id() } != style::DEFAULT_ID {
                    styled = true;
                    break;
                }
            }
            unsafe { (*dst_row).set_styled(styled) };
        }

        // Zero the source now that the copy is complete. `clear_cells` cannot
        // be used because it would release the storage we just moved.
        unsafe { std::ptr::write_bytes(src, 0, len) };
        if len == usize::from(self.size.cols) {
            unsafe {
                (*src_row).set_grapheme(false);
                (*src_row).set_hyperlink(false);
                (*src_row).set_styled(false);
                (*src_row).set_kitty_virtual_placeholder(false);
            }
        }
    }

    /// Move a hyperlink from one cell to another.
    ///
    /// # Safety
    ///
    /// `src` must have a hyperlink, `dst` must not, and both must belong to
    /// this page.
    unsafe fn move_hyperlink(&mut self, src: *mut Cell, dst: *mut Cell) {
        debug_assert!(unsafe { (*src).is_hyperlink() });
        debug_assert!(!unsafe { (*dst).is_hyperlink() });

        let src_offset = get_offset(self.memory, src);
        let dst_offset = get_offset(self.memory, dst);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
        let entry = map.get_entry(&src_offset).expect("missing hyperlink entry");
        let value = unsafe { *entry.value_ptr };
        map.remove_by_ptr(entry.key_ptr);
        map.put_assume_capacity_no_clobber(dst_offset, value);
    }

    /// Swap two cells in the same row as quickly as possible.
    ///
    /// # Safety
    ///
    /// Both cells must belong to this page.
    pub unsafe fn swap_cells(&mut self, src: *mut Cell, dst: *mut Cell) {
        // Graphemes are keyed by cell offset, so they must follow the cells.
        if unsafe { (*src).has_grapheme() || (*dst).has_grapheme() } {
            match (unsafe { (*src).has_grapheme() }, unsafe {
                (*dst).has_grapheme()
            }) {
                (true, false) => unsafe { self.move_grapheme(src, dst) },
                (false, true) => unsafe { self.move_grapheme(dst, src) },
                (true, true) => {
                    // Both have graphemes, so swap the map values directly.
                    let src_offset = get_offset(self.memory, src);
                    let dst_offset = get_offset(self.memory, dst);
                    // SAFETY: the map was initialized over this page's memory.
                    let mut map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };
                    let src_entry = map.get_entry(&src_offset).unwrap();
                    let dst_entry = map.get_entry(&dst_offset).unwrap();
                    let src_value = unsafe { *src_entry.value_ptr };
                    let dst_value = unsafe { *dst_entry.value_ptr };
                    unsafe {
                        *src_entry.value_ptr = dst_value;
                        *dst_entry.value_ptr = src_value;
                    }
                }
                (false, false) => {}
            }
        }

        // Hyperlinks are keyed by cell offset too.
        if unsafe { (*src).is_hyperlink() || (*dst).is_hyperlink() } {
            match (unsafe { (*src).is_hyperlink() }, unsafe {
                (*dst).is_hyperlink()
            }) {
                (true, false) => unsafe { self.move_hyperlink(src, dst) },
                (false, true) => unsafe { self.move_hyperlink(dst, src) },
                (true, true) => {
                    let src_offset = get_offset(self.memory, src);
                    let dst_offset = get_offset(self.memory, dst);
                    // SAFETY: the map was initialized over this page's memory.
                    let mut map =
                        unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
                    let src_entry = map.get_entry(&src_offset).unwrap();
                    let dst_entry = map.get_entry(&dst_offset).unwrap();
                    let src_value = unsafe { *src_entry.value_ptr };
                    let dst_value = unsafe { *dst_entry.value_ptr };
                    unsafe {
                        *src_entry.value_ptr = dst_value;
                        *dst_entry.value_ptr = src_value;
                    }
                }
                (false, false) => {}
            }
        }

        // Styles are keyed by ID and the refcounts do not change, so swapping
        // the cell metadata is enough.
        unsafe { std::ptr::swap(src, dst) };
    }

    /// The number of cells that can still get a hyperlink before the map is
    /// full.
    pub fn hyperlink_cells_free(&self) -> usize {
        self.hyperlink_capacity()
            .saturating_sub(self.hyperlink_count())
    }

    /// Link a run of freshly written cells to a hyperlink, in bulk.
    ///
    /// The cells must already have their hyperlink flag set and must not have
    /// had a hyperlink before. The map must have room for every cell.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page and `cells` must point at `len` cells of
    /// that row.
    pub unsafe fn set_hyperlink_run(
        &mut self,
        row: *mut Row,
        cells: *const Cell,
        len: usize,
        id: hyperlink::Id,
    ) {
        assert!(len <= self.hyperlink_cells_free());

        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.hyperlink_map.map(self.memory, Default::default()) };
        for i in 0..len {
            // SAFETY: `i < len`.
            let cell = unsafe { cells.add(i) };
            let offset = get_offset(self.memory, cell);
            map.put_assume_capacity_no_clobber(offset, id);
        }

        unsafe { (*row).set_hyperlink(true) };
        // SAFETY: the set was initialized over this page's memory and `len`
        // cells now reference `id`.
        unsafe {
            self.hyperlink_set
                .use_multiple(self.memory, id, len as super::size::CellCountInt);
        }
    }

    /// Store a copy of `cps` in the grapheme allocator.
    ///
    /// Returns `None` if the allocator is full.
    fn alloc_grapheme(&mut self, cps: &[u32]) -> Option<OffsetSlice<u32>> {
        // SAFETY: the allocator was initialized over this page's memory.
        let buf = unsafe {
            self.grapheme_alloc
                .alloc::<u32>(self.memory, cps.len())
                .ok()?
        };
        buf.copy_from_slice(cps);
        Some(OffsetSlice::new(
            get_offset(self.memory, buf.as_ptr()),
            buf.len(),
        ))
    }

    /// Set the graphemes for the cell at the given column and row.
    pub(crate) fn set_graphemes_at(
        &mut self,
        x: usize,
        y: usize,
        cps: &[u32],
    ) -> Result<(), GraphemeError> {
        let rac = self.get_row_and_cell(x, y);
        // SAFETY: both pointers are from this page and the coordinates were
        // checked before deriving them. No shared slice was used for the cell.
        unsafe { self.set_graphemes(rac.row, rac.cell, cps) }
    }

    /// Set the graphemes for a cell.
    ///
    /// The cell must be a single codepoint and must not already have
    /// graphemes. Input beyond [`GRAPHEME_MAX_LEN`] codepoints is ignored.
    ///
    /// # Safety
    ///
    /// `row` and `cell` must belong to this page.
    pub unsafe fn set_graphemes(
        &mut self,
        row: *mut Row,
        cell: *mut Cell,
        cps: &[u32],
    ) -> Result<(), GraphemeError> {
        assert!(unsafe { (*cell).codepoint() } > 0);
        assert_eq!(ContentTag::Codepoint, unsafe { (*cell).content_tag() });

        let stored = &cps[..cps.len().min(GRAPHEME_MAX_LEN)];
        let slice = self
            .alloc_grapheme(stored)
            .ok_or(GraphemeError::GraphemeAllocOutOfMemory)?;

        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };
        if map.put_no_clobber(cell_offset, slice).is_err() {
            self.free_grapheme(slice);
            return Err(GraphemeError::GraphemeMapOutOfMemory);
        }

        unsafe {
            (*cell).set_content_tag(ContentTag::CodepointGrapheme);
            (*row).set_grapheme(true);
        }
        Ok(())
    }

    /// Append a grapheme codepoint to the cell at the given column and row.
    pub(crate) fn append_grapheme_at(
        &mut self,
        x: usize,
        y: usize,
        cp: u32,
    ) -> Result<(), super::bitmap_allocator::AllocError> {
        let rac = self.get_row_and_cell(x, y);
        // SAFETY: both pointers are from this page and the coordinates were
        // checked before deriving them. No shared slice was used for the cell.
        unsafe { self.append_grapheme(rac.row, rac.cell, cp) }
    }

    /// Append `cp` to a cell as a grapheme codepoint.
    ///
    /// Additional codepoints are ignored once the cell has
    /// [`GRAPHEME_MAX_LEN`] of them.
    ///
    /// # Safety
    ///
    /// `row` and `cell` must belong to this page.
    pub unsafe fn append_grapheme(
        &mut self,
        row: *mut Row,
        cell: *mut Cell,
        cp: u32,
    ) -> Result<(), super::bitmap_allocator::AllocError> {
        debug_assert!(unsafe { (*cell).codepoint() } != 0);

        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };

        // A cell without graphemes needs a fresh one-codepoint slice.
        if unsafe { (*cell).content_tag() } != ContentTag::CodepointGrapheme {
            let slice = self
                .alloc_grapheme(&[cp])
                .ok_or(super::bitmap_allocator::AllocError::OutOfMemory)?;

            if map.put_no_clobber(cell_offset, slice).is_err() {
                self.free_grapheme(slice);
                return Err(super::bitmap_allocator::AllocError::OutOfMemory);
            }

            unsafe {
                (*cell).set_content_tag(ContentTag::CodepointGrapheme);
                (*row).set_grapheme(true);
            }
            return Ok(());
        }

        debug_assert!(unsafe { (*row).grapheme() });

        // SAFETY: the cell has a grapheme, so the map has an entry for it.
        let slice_ptr = map.get_ptr(&cell_offset).expect("missing grapheme");
        let slice = unsafe { *slice_ptr };

        // Bound the input: this also prevents repeated chunk growth from
        // becoming quadratic on hostile input.
        if slice.len >= GRAPHEME_MAX_LEN {
            return Ok(());
        }

        // If the slice doesn't fill its last chunk there is room in place.
        if !slice.len.is_multiple_of(GRAPHEME_CHUNK_LEN) {
            // The allocator rounds up to whole chunks, so the slot after the
            // logical end is inside the current allocation.
            let cps = unsafe { slice.offset.ptr(self.memory) };
            unsafe { cps.add(slice.len).write(cp) };
            unsafe { (*slice_ptr).len += 1 };
            return Ok(());
        }

        // The last chunk is full, so allocate a larger slice and copy.
        let new = unsafe {
            self.grapheme_alloc
                .alloc::<u32>(self.memory, slice.len + 1)
                .map_err(|_| super::bitmap_allocator::AllocError::OutOfMemory)?
        };
        let old = unsafe { slice.slice(self.memory) };
        new[..old.len()].copy_from_slice(old);
        new[old.len()] = cp;

        unsafe {
            *slice_ptr = OffsetSlice::new(get_offset(self.memory, new.as_ptr()), old.len() + 1);
        }
        self.free_grapheme(slice);
        Ok(())
    }

    /// The codepoints added to `cell` beyond its first codepoint.
    ///
    /// Text-block metadata stored in the tail is stripped, so callers see the
    /// text that OSC 66 asked to display.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page.
    pub unsafe fn lookup_grapheme(&self, cell: *const Cell) -> Option<&[u32]> {
        let raw = unsafe { self.lookup_grapheme_raw(cell) }?;
        if raw.first() == Some(&super::text_sizing::TEXT_BLOCK_META_MARKER) {
            return raw.get(super::text_sizing::TEXT_BLOCK_META_WORDS..);
        }
        Some(raw)
    }

    /// The raw grapheme tail, including any text-block metadata.
    ///
    /// Used when copying rows and snapshots, where the metadata must survive.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page.
    pub unsafe fn lookup_grapheme_raw(&self, cell: *const Cell) -> Option<&[u32]> {
        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };
        let slice = map.get(&cell_offset)?;
        Some(unsafe { slice.slice(self.memory) })
    }

    /// Decode the sparse geometry stored for a cell of a partial text block.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page.
    pub unsafe fn lookup_text_block_meta(
        &self,
        cell: *const Cell,
    ) -> Option<super::text_sizing::BlockCellMeta> {
        if !unsafe { (*cell).is_text_block() } {
            return None;
        }
        let raw = unsafe { self.lookup_grapheme_raw(cell) }?;
        if raw.first() != Some(&super::text_sizing::TEXT_BLOCK_META_MARKER) {
            return None;
        }
        let first = *raw.get(1)?;
        let second = *raw.get(2)?;
        super::text_sizing::BlockCellMeta::decode(first, second)
    }

    /// Set the tail and optional text-block metadata for a fresh text cell.
    ///
    /// The cell's first codepoint remains in its content bits, matching the
    /// normal grapheme representation. Metadata is prepended to the tail so
    /// raw copies preserve it.
    pub(crate) fn set_text_block_graphemes_at(
        &mut self,
        x: usize,
        y: usize,
        user_tail: &[u32],
        meta: Option<super::text_sizing::BlockCellMeta>,
    ) -> Result<(), GraphemeError> {
        let mut raw = Vec::with_capacity(
            user_tail.len()
                + if meta.is_some() {
                    super::text_sizing::TEXT_BLOCK_META_WORDS
                } else {
                    0
                },
        );
        if let Some(meta) = meta {
            let [first, second] = meta.encode();
            raw.push(super::text_sizing::TEXT_BLOCK_META_MARKER);
            raw.push(first);
            raw.push(second);
        }
        raw.extend_from_slice(user_tail);
        if raw.is_empty() {
            return Ok(());
        }
        let rac = self.get_row_and_cell(x, y);
        // SAFETY: both pointers are from this page and the coordinates were
        // checked before deriving them.
        unsafe { self.set_graphemes(rac.row, rac.cell, &raw) }
    }

    /// Move the graphemes from one cell to another.
    ///
    /// This does not change the cells' content tags; callers are responsible
    /// for those.
    ///
    /// # Safety
    ///
    /// `src` must have graphemes, `dst` must not, and both must belong to this
    /// page.
    pub unsafe fn move_grapheme(&mut self, src: *mut Cell, dst: *mut Cell) {
        debug_assert!(unsafe { (*src).has_grapheme() });
        debug_assert!(!unsafe { (*dst).has_grapheme() });

        let src_offset = get_offset(self.memory, src);
        let dst_offset = get_offset(self.memory, dst);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };
        let entry = map.get_entry(&src_offset).expect("missing grapheme");
        let value = unsafe { *entry.value_ptr };
        map.remove_by_ptr(entry.key_ptr);
        map.put_assume_capacity_no_clobber(dst_offset, value);
    }

    /// Clear the graphemes for a cell, freeing their storage.
    ///
    /// # Safety
    ///
    /// `cell` must belong to this page and have graphemes.
    pub unsafe fn clear_grapheme(&mut self, cell: *mut Cell) {
        debug_assert!(unsafe { (*cell).has_grapheme() });

        let cell_offset = get_offset(self.memory, cell);
        // SAFETY: the map was initialized over this page's memory.
        let mut map = unsafe { self.grapheme_map.map(self.memory, Default::default()) };
        let entry = map.get_entry(&cell_offset).expect("missing grapheme");
        let slice = unsafe { *entry.value_ptr };
        self.free_grapheme(slice);
        map.remove_by_ptr(entry.key_ptr);

        unsafe { (*cell).set_content_tag(ContentTag::Codepoint) };
    }

    /// Free a grapheme slice previously returned by [`Page::alloc_grapheme`].
    fn free_grapheme(&mut self, slice: OffsetSlice<u32>) {
        // SAFETY: `slice` was allocated from this page's grapheme allocator.
        let cps = unsafe { slice.slice(self.memory) };
        unsafe { self.grapheme_alloc.free(self.memory, cps) };
    }

    /// Clear the row's grapheme flag if none of its cells has graphemes.
    ///
    /// # Safety
    ///
    /// `row` must belong to this page.
    pub unsafe fn update_row_grapheme_flag(&mut self, row: *mut Row) {
        // SAFETY: guaranteed by the caller.
        let cells = unsafe { self.get_cells(row) };
        if cells.iter().any(|cell| cell.has_grapheme()) {
            return;
        }
        unsafe { (*row).set_grapheme(false) };
    }

    /// The number of cells with grapheme data.
    pub fn grapheme_count(&self) -> usize {
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.grapheme_map.map(self.backing(), Default::default()) };
        map.count() as usize
    }

    /// The number of cells that can have grapheme data.
    pub fn grapheme_capacity(&self) -> usize {
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.grapheme_map.map(self.backing(), Default::default()) };
        map.capacity() as usize
    }

    /// True if any row of the page is dirty.
    pub fn is_dirty(&self) -> bool {
        if self.dirty {
            return true;
        }

        self.rows_at(0, usize::from(self.size.rows))
            .iter()
            .any(|row| row.dirty())
    }

    /// The number of cells with a hyperlink, not the number of unique links.
    pub fn hyperlink_count(&self) -> usize {
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.hyperlink_map.map(self.backing(), Default::default()) };
        map.count() as usize
    }

    /// The number of cells that can have a hyperlink.
    pub fn hyperlink_capacity(&self) -> usize {
        // SAFETY: the map was initialized over this page's memory.
        let map = unsafe { self.hyperlink_map.map(self.backing(), Default::default()) };
        map.max_load() as usize
    }

    /// Verify the internal consistency of the page.
    ///
    /// This is not fast: it scans every cell and builds maps of the styles
    /// and hyperlinks in use. It is meant for assertions, tests, and
    /// deserialization, not for hot paths.
    ///
    /// Unlike Ghostty, this does not log warnings; it simply returns the
    /// first error found.
    pub fn verify_integrity(&self) -> Result<(), IntegrityError> {
        use std::collections::HashMap;

        if self.size.rows == 0 {
            return Err(IntegrityError::ZeroRowCount);
        }
        if self.size.cols == 0 {
            return Err(IntegrityError::ZeroColCount);
        }

        let cols = usize::from(self.size.cols);
        let rows = usize::from(self.size.rows);
        let grapheme_count = self.grapheme_count();

        let mut graphemes_seen = 0usize;
        let mut styles_seen: HashMap<u16, usize> = HashMap::new();
        let mut hyperlinks_seen: HashMap<hyperlink::Id, usize> = HashMap::new();

        for y in 0..rows {
            let row = self.get_row(y);
            // SAFETY: `row` belongs to this page.
            let cells = unsafe { self.get_cells(row) };
            let row_graphemes_start = graphemes_seen;

            // A blank row must be entirely zero and use no managed memory.
            if unsafe { (*row).blank() } {
                if unsafe { (*row).managed_memory() } {
                    return Err(IntegrityError::BlankRowHasContent);
                }
                if cells.iter().any(|cell| !cell.is_zero()) {
                    return Err(IntegrityError::BlankRowHasContent);
                }
            }

            for (x, cell) in cells.iter().enumerate() {
                if cell.has_grapheme() {
                    // Grapheme data must exist when the cell says it does.
                    if unsafe { self.lookup_grapheme(cell) }.is_none() {
                        return Err(IntegrityError::MissingGraphemeData);
                    }
                    graphemes_seen += 1;
                } else if grapheme_count > 0 && unsafe { self.lookup_grapheme(cell) }.is_some() {
                    return Err(IntegrityError::UnmarkedGraphemeCell);
                }

                if cell.style_id() != style::DEFAULT_ID {
                    // `get` asserts that the ID is live in the set.
                    let _ = unsafe { self.styles.get(self.memory, cell.style_id()) };

                    if !unsafe { (*row).styled() } {
                        return Err(IntegrityError::UnmarkedStyleRow);
                    }

                    *styles_seen.entry(cell.style_id()).or_insert(0) += 1;
                }

                if cell.is_hyperlink() {
                    let Some(id) = (unsafe { self.lookup_hyperlink(cell) }) else {
                        return Err(IntegrityError::MissingHyperlinkData);
                    };

                    if !unsafe { (*row).hyperlink() } {
                        return Err(IntegrityError::UnmarkedHyperlinkRow);
                    }

                    *hyperlinks_seen.entry(id).or_insert(0) += 1;

                    // `get` asserts that the ID is live in the set.
                    let _ = unsafe { self.hyperlink_set.get(self.memory, id) };
                } else if unsafe { self.lookup_hyperlink(cell) }.is_some() {
                    return Err(IntegrityError::UnmarkedHyperlinkCell);
                }

                match cell.wide() {
                    Wide::Narrow | Wide::Wide => {}
                    Wide::SpacerTail => {
                        if x == 0 {
                            return Err(IntegrityError::InvalidSpacerTailLocation);
                        }
                        if cells[x - 1].wide() != Wide::Wide {
                            return Err(IntegrityError::InvalidSpacerTailLocation);
                        }
                    }
                    Wide::SpacerHead => {
                        if x != cols - 1 {
                            return Err(IntegrityError::InvalidSpacerHeadLocation);
                        }
                        if !unsafe { (*row).wrap() } {
                            return Err(IntegrityError::UnwrappedSpacerHead);
                        }
                    }
                }
            }

            if graphemes_seen > row_graphemes_start && !unsafe { (*row).grapheme() } {
                return Err(IntegrityError::UnmarkedGraphemeRow);
            }
        }

        // A page can retain grapheme memory from trimmed rows, so we only
        // check that we did not see more than the allocator reports.
        if graphemes_seen > grapheme_count {
            return Err(IntegrityError::InvalidGraphemeCount);
        }

        for (&id, &seen) in &styles_seen {
            // SAFETY: `id` was observed on a cell and `get` above asserted it
            // is live.
            let refs = unsafe { self.styles.ref_count(self.memory, id) };
            if (refs as usize) < seen {
                return Err(IntegrityError::MismatchedStyleRef);
            }
        }

        for (&id, &seen) in &hyperlinks_seen {
            // SAFETY: `id` was observed on a cell and `get` above asserted it
            // is live.
            let refs = unsafe { self.hyperlink_set.ref_count(self.memory, id) };
            if (refs as usize) < seen {
                return Err(IntegrityError::MismatchedHyperlinkRef);
            }
        }

        // Ghostty also computes zombie styles here, but its check is
        // disabled, so there is nothing to verify.

        Ok(())
    }

    /// How much managed memory the page is using.
    pub fn usage(&self) -> Usage {
        let memory = self.backing();
        // SAFETY: all storage was initialized over this page's memory.
        unsafe {
            Usage {
                styles: Amount {
                    used: self.styles.count(),
                    capacity: self.styles.capacity(),
                },
                grapheme_bytes: Amount {
                    used: self.grapheme_alloc.used_bytes(memory),
                    capacity: self.grapheme_alloc.capacity_bytes(),
                },
                string_bytes: Amount {
                    used: self.string_alloc.used_bytes(memory),
                    capacity: self.string_alloc.capacity_bytes(),
                },
                hyperlink_set: Amount {
                    used: self.hyperlink_set.count(),
                    capacity: self.hyperlink_set.capacity(),
                },
                hyperlink_map: Amount {
                    used: self.hyperlink_count(),
                    capacity: self.hyperlink_capacity(),
                },
            }
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.deinit();
    }
}

/// A row and one of its cells, both borrowed from a page as raw pointers.
///
/// The pointers stay valid as long as the page's backing memory does. Callers
/// dereference them with the page's invariants in mind.
#[derive(Debug, Clone, Copy)]
pub struct RowAndCell {
    pub row: *mut Row,
    pub cell: *mut Cell,
}

/// An amount of one kind of storage in use and available, in the same unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amount {
    pub used: usize,
    pub capacity: usize,
}

/// The amount of each kind of managed storage a page uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Styles in use, out of the number of styles the set can hold.
    pub styles: Amount,

    /// Bytes of grapheme data in use, out of the bytes available.
    pub grapheme_bytes: Amount,

    /// Bytes of string data in use, out of the bytes available.
    pub string_bytes: Amount,

    /// Unique hyperlinks in use, out of the number of hyperlinks the set can
    /// hold.
    pub hyperlink_set: Amount,

    /// Cells with a hyperlink, out of the number of cells the map can hold.
    pub hyperlink_map: Amount,
}

/// The memory layout of a page for a given capacity.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub total_size: usize,
    pub rows_start: usize,
    pub rows_size: usize,
    pub cells_start: usize,
    pub cells_size: usize,
    pub styles_start: usize,
    pub styles_layout: super::ref_counted_set::RefCountedSetLayout<style::Style, u16, u16>,
    pub grapheme_alloc_start: usize,
    pub grapheme_alloc_layout: super::bitmap_allocator::Layout,
    pub grapheme_map_start: usize,
    pub grapheme_map_layout: super::hash_map::Layout,
    pub string_alloc_start: usize,
    pub string_alloc_layout: super::bitmap_allocator::Layout,
    pub hyperlink_map_start: usize,
    pub hyperlink_map_layout: super::hash_map::Layout,
    pub hyperlink_set_start: usize,
    pub hyperlink_set_layout:
        super::ref_counted_set::RefCountedSetLayout<hyperlink::PageEntry, u16, u16>,
    pub capacity: Capacity,
}

/// The metadata block of a page.
#[derive(Debug, Clone, Copy)]
pub struct MetaLayout {
    pub total_size: usize,
    pub styles_start: usize,
    pub styles_layout: super::ref_counted_set::RefCountedSetLayout<style::Style, u16, u16>,
    pub grapheme_alloc_start: usize,
    pub grapheme_alloc_layout: super::bitmap_allocator::Layout,
    pub grapheme_map_start: usize,
    pub grapheme_map_layout: super::hash_map::Layout,
    pub string_alloc_start: usize,
    pub string_alloc_layout: super::bitmap_allocator::Layout,
    pub hyperlink_set_start: usize,
    pub hyperlink_set_layout:
        super::ref_counted_set::RefCountedSetLayout<hyperlink::PageEntry, u16, u16>,
    pub hyperlink_map_start: usize,
    pub hyperlink_map_layout: super::hash_map::Layout,
}

impl MetaLayout {
    /// The alignment of the block's start: the largest alignment any member
    /// requires.
    pub const ALIGNMENT: usize = max_usize(
        style::Set::BASE_ALIGN,
        max_usize(
            GraphemeAlloc::BASE_ALIGN,
            max_usize(
                GraphemeMap::BASE_ALIGN,
                max_usize(
                    StringAlloc::BASE_ALIGN,
                    max_usize(hyperlink::Set::BASE_ALIGN, hyperlink::Map::BASE_ALIGN),
                ),
            ),
        ),
    );

    /// Compute the layout of the metadata block for the given capacity.
    pub fn init(cap: Capacity) -> Self {
        let styles_layout = style::Set::layout(usize::from(cap.styles));
        let styles_start = 0;
        let styles_end = styles_start + styles_layout.total_size;

        let grapheme_alloc_layout = GraphemeAlloc::layout(cap.grapheme_bytes as usize);
        let grapheme_alloc_start = align_forward(styles_end, GraphemeAlloc::BASE_ALIGN);
        let grapheme_alloc_end = grapheme_alloc_start + grapheme_alloc_layout.total_size;

        let grapheme_count: u32 = if cap.grapheme_bytes == 0 {
            0
        } else {
            // Use div_ceil to match the allocator's layout, which rounds up.
            let base = (cap.grapheme_bytes as usize).div_ceil(GRAPHEME_CHUNK);
            base.next_power_of_two() as u32
        };
        let grapheme_map_layout = GraphemeMap::layout(grapheme_count);
        let grapheme_map_start = align_forward(grapheme_alloc_end, GraphemeMap::BASE_ALIGN);
        let grapheme_map_end = grapheme_map_start + grapheme_map_layout.total_size;

        let string_layout = StringAlloc::layout(cap.string_bytes as usize);
        let string_start = align_forward(grapheme_map_end, StringAlloc::BASE_ALIGN);
        let string_end = string_start + string_layout.total_size;

        let hyperlink_count = usize::from(cap.hyperlink_bytes) / hyperlink::SET_ITEM_SIZE;
        let hyperlink_set_layout = hyperlink::Set::layout(hyperlink_count);
        let hyperlink_set_start = align_forward(string_end, hyperlink::Set::BASE_ALIGN);
        let hyperlink_set_end = hyperlink_set_start + hyperlink_set_layout.total_size;

        let hyperlink_map_layout = hyperlink::Map::layout(u32::from(cap.hyperlink_cells));
        let hyperlink_map_start = align_forward(hyperlink_set_end, hyperlink::Map::BASE_ALIGN);
        let hyperlink_map_end = hyperlink_map_start + hyperlink_map_layout.total_size;

        Self {
            total_size: hyperlink_map_end,
            styles_start,
            styles_layout,
            grapheme_alloc_start,
            grapheme_alloc_layout,
            grapheme_map_start,
            grapheme_map_layout,
            string_alloc_start: string_start,
            string_alloc_layout: string_layout,
            hyperlink_set_start,
            hyperlink_set_layout,
            hyperlink_map_start,
            hyperlink_map_layout,
        }
    }
}

/// Layout helper for the style set.
const fn max_usize(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}
fn align_forward(value: usize, alignment: usize) -> usize {
    debug_assert!(alignment.is_power_of_two());
    (value + alignment - 1) & !(alignment - 1)
}

fn align_backward(value: usize, alignment: usize) -> usize {
    debug_assert!(alignment.is_power_of_two());
    value & !(alignment - 1)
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

    #[test]
    fn page_layout_can_take_a_maxed_capacity() {
        // A maxed-out capacity must fit within a page layout without
        // triggering overflow. Note that it exceeds the max page size, so it
        // can't be used to initialize a page, but it should lay out.
        let cap = Capacity {
            cols: u16::MAX,
            rows: u16::MAX,
            styles: u16::MAX,
            hyperlink_bytes: u16::MAX,
            hyperlink_cells: u16::MAX,
            grapheme_bytes: u32::MAX,
            string_bytes: u32::MAX,
        };

        let _ = Page::layout(cap);
    }

    #[test]
    fn page_capacity_adjust_cols_down() {
        let original = STD_CAPACITY;
        let original_size = Page::layout(original).total_size;
        let adjusted = original
            .adjust(Adjustment {
                cols: Some(original.cols / 2),
            })
            .unwrap();
        let adjusted_size = Page::layout(adjusted).total_size;
        assert_eq!(original_size, adjusted_size);

        // If one more row still fits, adjust is not producing enough rows.
        let mut bigger = adjusted;
        bigger.rows += 1;
        let bigger_size = Page::layout(bigger).total_size;
        assert!(bigger_size > original_size);
    }

    #[test]
    fn page_capacity_adjust_cols_down_to_1() {
        let original = STD_CAPACITY;
        let original_size = Page::layout(original).total_size;
        let adjusted = original.adjust(Adjustment { cols: Some(1) }).unwrap();
        let adjusted_size = Page::layout(adjusted).total_size;
        assert_eq!(original_size, adjusted_size);

        let mut bigger = adjusted;
        bigger.rows += 1;
        let bigger_size = Page::layout(bigger).total_size;
        assert!(bigger_size > original_size);
    }

    #[test]
    fn page_capacity_adjust_cols_up() {
        let original = STD_CAPACITY;
        let original_size = Page::layout(original).total_size;
        let adjusted = original
            .adjust(Adjustment {
                cols: Some(original.cols * 2),
            })
            .unwrap();
        let adjusted_size = Page::layout(adjusted).total_size;
        assert_eq!(original_size, adjusted_size);

        let mut bigger = adjusted;
        bigger.rows += 1;
        let bigger_size = Page::layout(bigger).total_size;
        assert!(bigger_size > original_size);
    }

    #[test]
    fn page_capacity_adjust_cols_sweep() {
        let mut cap = STD_CAPACITY;
        let original_cols = cap.cols;
        let original_size = Page::layout(cap).total_size;
        for c in 1..original_cols * 2 {
            cap = cap.adjust(Adjustment { cols: Some(c) }).unwrap();
            let adjusted_size = Page::layout(cap).total_size;
            assert_eq!(original_size, adjusted_size);

            let mut bigger = cap;
            bigger.rows += 1;
            let bigger_size = Page::layout(bigger).total_size;
            assert!(bigger_size > original_size);
        }
    }

    #[test]
    fn page_capacity_adjust_cols_too_high() {
        let original = STD_CAPACITY;
        assert_eq!(
            Err(CapacityError::OutOfMemory),
            original.adjust(Adjustment {
                cols: Some(u16::MAX)
            })
        );
    }

    #[test]
    fn capacity_max_cols_basic() {
        let cap = STD_CAPACITY;
        let max = cap.max_cols().unwrap();

        // maxCols should be >= current cols since the current capacity is
        // valid.
        assert!(max >= cap.cols);

        // Adjusting to maxCols should succeed with at least one row.
        let adjusted = cap.adjust(Adjustment { cols: Some(max) }).unwrap();
        assert!(adjusted.rows >= 1);

        // Adjusting to maxCols + 1 should fail.
        assert_eq!(
            Err(CapacityError::OutOfMemory),
            cap.adjust(Adjustment {
                cols: Some(max + 1)
            })
        );
    }

    #[test]
    fn capacity_max_cols_preserves_total_size() {
        let cap = STD_CAPACITY;
        let original_size = Page::layout(cap).total_size;
        let max = cap.max_cols().unwrap();
        let adjusted = cap.adjust(Adjustment { cols: Some(max) }).unwrap();
        let adjusted_size = Page::layout(adjusted).total_size;
        assert_eq!(original_size, adjusted_size);
    }

    #[test]
    fn capacity_max_cols_with_1_row_exactly() {
        let cap = STD_CAPACITY;
        let max = cap.max_cols().unwrap();
        let adjusted = cap.adjust(Adjustment { cols: Some(max) }).unwrap();
        assert_eq!(1, adjusted.rows);
    }

    #[test]
    fn capacity_adjust_clamps_rows_to_cell_count_int() {
        // A max-width page narrowed to one column frees enough memory for far
        // more rows than a page can hold. The row count must be capped, and
        // the page must still fit in the original memory size.
        let cap = Capacity {
            cols: u16::MAX,
            rows: 4,
            styles: 0,
            hyperlink_bytes: 0,
            hyperlink_cells: 64,
            grapheme_bytes: 0,
            string_bytes: 0,
        };
        let adjusted = cap.adjust(Adjustment { cols: Some(1) }).unwrap();
        assert_eq!(u16::MAX, adjusted.rows);
        assert!(Page::layout(adjusted).total_size <= Page::layout(cap).total_size);
    }

    #[test]
    fn capacity_fit_rows() {
        let cap = STD_CAPACITY;
        let total_size = Page::layout(cap).total_size;

        // The same size fits at least the same rows, and one row more would
        // not fit.
        let same = cap.fit_rows(total_size).unwrap();
        assert!(same.rows >= cap.rows);
        assert!(Page::layout(same).total_size <= total_size);
        let mut more = same;
        more.rows += 1;
        assert!(Page::layout(more).total_size > total_size);

        // Half the size fits fewer rows and keeps every other field.
        let half = cap.fit_rows(total_size / 2).unwrap();
        assert!(half.rows < cap.rows);
        assert!(Page::layout(half).total_size <= total_size / 2);
        assert_eq!(cap.cols, half.cols);
        assert_eq!(cap.styles, half.styles);

        // No room for even one row.
        assert_eq!(None, cap.fit_rows(0));
        assert_eq!(None, cap.fit_rows(Page::meta_layout(cap).total_size));
    }

    fn test_capacity(cols: u16, rows: u16, styles: u16) -> Capacity {
        Capacity {
            cols,
            rows,
            styles,
            ..Capacity::default()
        }
    }

    #[test]
    fn page_init() {
        let mut page = Page::init(test_capacity(120, 80, 32)).unwrap();
        assert_eq!(
            Size {
                cols: 120,
                rows: 80
            },
            page.size
        );
        assert!(!page.is_dirty());
        page.deinit();
        assert!(page.memory.is_null());
    }

    #[test]
    fn page_read_and_write_cells() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: `get_row_and_cell` returns cells of this page.
            unsafe { rac.cell.write(Cell::init(y as u32)) };
        }

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: see above.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }

        page.deinit();
    }

    #[test]
    fn page_usage() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // An empty page uses nothing, out of everything it has room for.
        let empty = page.usage();
        assert_eq!(0, empty.styles.used);
        assert_eq!(page.styles.capacity(), empty.styles.capacity);
        assert_eq!(0, empty.grapheme_bytes.used);
        assert_eq!(
            page.grapheme_alloc.capacity_bytes(),
            empty.grapheme_bytes.capacity
        );
        assert_eq!(0, empty.string_bytes.used);
        assert_eq!(0, empty.hyperlink_set.used);
        assert_eq!(0, empty.hyperlink_map.used);

        // One style.
        let mut style = style::Style::DEFAULT;
        style.set_bold(true);
        // SAFETY: the set was initialized over this page's memory.
        unsafe { page.styles.add(page.memory, style) }.unwrap();
        assert_eq!(1, page.usage().styles.used);

        // One hyperlink on one cell. The link's URI is string data.
        let link = hyperlink::Hyperlink {
            id: hyperlink::HyperlinkId::Implicit(0),
            uri: b"https://example.com".to_vec(),
        };
        let id = page.insert_hyperlink(&link).unwrap();
        {
            let rac = page.get_row_and_cell(0, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.hyperlink_set.use_ref(page.memory, id);
            }
            unsafe { page.set_hyperlink(rac.row, rac.cell, id) }.unwrap();
        }

        let linked = page.usage();
        assert!(linked.string_bytes.used > 0);
        assert_eq!(1, linked.hyperlink_set.used);
        assert_eq!(page.hyperlink_set.capacity(), linked.hyperlink_set.capacity);
        assert_eq!(1, linked.hyperlink_map.used);
        assert_eq!(page.hyperlink_capacity(), linked.hyperlink_map.capacity);

        // The same link on half the map's capacity fills the map and not the
        // set: the two tables are measured independently.
        let half_map = page.hyperlink_capacity() / 2;
        for i in 1..half_map {
            let x = i % usize::from(page.size.cols);
            let y = i / usize::from(page.size.cols);
            let rac = page.get_row_and_cell(x, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.hyperlink_set.use_ref(page.memory, id);
            }
            unsafe { page.set_hyperlink(rac.row, rac.cell, id) }.unwrap();
        }
        let spread = page.usage();
        assert_eq!(half_map, spread.hyperlink_map.used);
        assert_eq!(1, spread.hyperlink_set.used);

        page.deinit();
    }

    #[test]
    fn page_append_grapheme_small() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init(0x09));

            // One.
            page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            assert!((*rac.row).grapheme());
            assert!((*rac.cell).has_grapheme());
            assert_eq!(&[0x0A], page.lookup_grapheme(rac.cell).unwrap());

            // Two.
            page.append_grapheme(rac.row, rac.cell, 0x0B).unwrap();
            assert!((*rac.row).grapheme());
            assert!((*rac.cell).has_grapheme());
            assert_eq!(&[0x0A, 0x0B], page.lookup_grapheme(rac.cell).unwrap());

            // Clear it.
            page.clear_grapheme(rac.cell);
            page.update_row_grapheme_flag(rac.row);
            assert!(!(*rac.row).grapheme());
            assert!(!(*rac.cell).has_grapheme());
        }

        page.deinit();
    }

    #[test]
    fn page_append_grapheme_larger_than_chunk() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);

        let count = GRAPHEME_CHUNK_LEN * 10;
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init(0x09));
            for i in 0..count {
                page.append_grapheme(rac.row, rac.cell, 0x0A + i as u32)
                    .unwrap();
            }

            let cps = page.lookup_grapheme(rac.cell).unwrap();
            assert_eq!(count, cps.len());
            for (i, &cp) in cps.iter().enumerate() {
                assert_eq!(0x0A + i as u32, cp);
            }
        }

        page.deinit();
    }

    #[test]
    fn page_append_grapheme_caps_codepoints_per_cell() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);

        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init('A' as u32));
            for i in 0..GRAPHEME_MAX_LEN + 16 {
                page.append_grapheme(rac.row, rac.cell, 0x0300 + i as u32)
                    .unwrap();
            }

            let cps = page.lookup_grapheme(rac.cell).unwrap();
            assert_eq!(GRAPHEME_MAX_LEN, cps.len());
            for (i, &cp) in cps.iter().enumerate() {
                assert_eq!(0x0300 + i as u32, cp);
            }
        }

        page.deinit();
    }

    #[test]
    fn page_set_graphemes_caps_codepoints_per_cell() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let input: Vec<u32> = (0..GRAPHEME_MAX_LEN + 16)
            .map(|i| 0x0300 + i as u32)
            .collect();

        let rac = page.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init('A' as u32));
            page.set_graphemes(rac.row, rac.cell, &input).unwrap();
            assert_eq!(
                GRAPHEME_MAX_LEN,
                page.lookup_grapheme(rac.cell).unwrap().len()
            );
        }

        page.deinit();
    }

    #[test]
    fn page_clear_grapheme_not_all_cells() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);
        let rac2 = page.get_row_and_cell(1, 0);

        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init(0x09));
            page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();

            rac2.cell.write(Cell::init(0x09));
            page.append_grapheme(rac2.row, rac2.cell, 0x0A).unwrap();

            // Clear the first one.
            page.clear_grapheme(rac.cell);
            page.update_row_grapheme_flag(rac.row);
            assert!((*rac.row).grapheme());
            assert!(!(*rac.cell).has_grapheme());
            assert!((*rac2.cell).has_grapheme());
        }

        page.deinit();
    }

    #[test]
    fn page_reset_row_marks_the_row_blank() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(3, 0);

        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init('A' as u32));
            (*rac.row).set_wrap(true);

            page.reset_row(rac.row);
            assert!((*rac.row).blank());
            assert!((*rac.row).dirty());
            assert!(!(*rac.row).wrap());

            // Row::reset is a single store and clears the blank flag.
            (*rac.row).reset();
            assert!(!(*rac.row).blank());
            assert!((*rac.row).dirty());
        }

        page.deinit();
    }

    #[test]
    fn page_move_cells_text_only() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // Write a row of distinct codepoints.
        for x in 0..usize::from(page.capacity.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }

        let src = page.get_row(0);
        let dst = page.get_row(1);
        let cols = usize::from(page.capacity.cols);
        // SAFETY: both rows belong to this page and the ranges are in bounds.
        unsafe { page.move_cells(src, 0, dst, 0, cols) };

        // The destination rows should have the text.
        for x in 0..cols {
            let rac = page.get_row_and_cell(x, 1);
            // SAFETY: the pointers belong to this page.
            assert_eq!(x as u32 + 1, unsafe { (*rac.cell).codepoint() });
        }

        // The source row should be blank.
        for x in 0..cols {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            assert_eq!(0, unsafe { (*rac.cell).codepoint() });
        }

        page.deinit();
    }

    #[test]
    fn page_move_cells_graphemes() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let cols = usize::from(page.size.cols);

        // Write every cell with text and a grapheme.
        for x in 0..cols {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init(x as u32 + 1));
                page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            }
        }
        let original_count = page.grapheme_count();

        let src = page.get_row(0);
        let dst = page.get_row(1);
        // SAFETY: both rows belong to this page and the ranges are in bounds.
        unsafe { page.move_cells(src, 0, dst, 0, cols) };
        assert_eq!(original_count, page.grapheme_count());

        // The destination cells have the text and the graphemes.
        for x in 0..cols {
            let rac = page.get_row_and_cell(x, 1);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(x as u32 + 1, (*rac.cell).codepoint());
                assert_eq!(&[0x0A], page.lookup_grapheme(rac.cell).unwrap());
            }
        }

        // The source row is blank.
        for x in 0..cols {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(0, (*rac.cell).codepoint());
                assert!(!(*rac.cell).has_grapheme());
            }
        }

        page.deinit();
    }

    #[test]
    fn page_clone() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(y as u32)) };
        }

        let mut page2 = page.duplicate().unwrap();
        assert_eq!(page2.capacity, page.capacity);

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }

        // Writing to the original must not affect the clone.
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(0)) };
        }

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(0, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_graphemes() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init(0x09));
            page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            page.append_grapheme(rac.row, rac.cell, 0x0B).unwrap();
        }

        let page2 = page.duplicate().unwrap();
        let rac2 = page2.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to the clone.
        unsafe {
            assert!((*rac2.row).grapheme());
            assert!((*rac2.cell).has_grapheme());
            assert_eq!(&[0x0A, 0x0B], page2.lookup_grapheme(rac2.cell).unwrap());
        }

        let mut page2 = page2;
        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_styles() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        let mut style = style::Style::DEFAULT;
        style.set_bold(true);
        // SAFETY: the set was initialized over this page's memory.
        let id = unsafe { page.styles.add(page.memory, style) }.unwrap();

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                (*rac.row).set_styled(true);
                let mut cell = Cell::init(x as u32 + 1);
                cell.set_style_id(id);
                rac.cell.write(cell);
                page.styles.use_ref(page.memory, id);
            }
        }

        let mut page2 = page.duplicate().unwrap();
        let cloned_id = unsafe { (*page2.get_row_and_cell(0, 0).cell).style_id() };

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert!((*rac.row).styled());
                assert_eq!(cloned_id, (*rac.cell).style_id());
            }
        }

        // The set is shared by the linear clone, so the ID resolves in the
        // original page too.
        let stored = unsafe { *page.styles.get(page.memory, cloned_id) };
        assert!(style.eql(stored));

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(y as u32)) };
        }

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2
            .clone_from(&page, 0, usize::from(page.size.rows))
            .unwrap();

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }

        // Writing to the original must not affect the clone.
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(0)) };
        }
        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from_shrink_columns() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(y as u32)) };
        }

        let mut page2 = Page::init(test_capacity(5, 10, 8)).unwrap();
        page2
            .clone_from(&page, 0, usize::from(page.size.rows))
            .unwrap();
        assert_eq!(5, page2.size.cols);

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from_partial() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(y as u32)) };
        }

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2.clone_from(&page, 0, 5).unwrap();

        for y in 0..5 {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(y as u32, unsafe { (*rac.cell).codepoint() });
        }
        for y in 5..usize::from(page2.size.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(0, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from_hyperlinks_exact_capacity() {
        let mut page = Page::init(test_capacity(50, 50, 8)).unwrap();

        let hyperlink_cap = page.hyperlink_capacity();
        assert!(hyperlink_cap <= usize::from(page.size.cols) * usize::from(page.size.rows));

        let link = hyperlink::Hyperlink {
            id: hyperlink::HyperlinkId::Implicit(0),
            uri: b"https://example.com".to_vec(),
        };
        let hyperlink_id = page.insert_hyperlink(&link).unwrap();

        // Fill exactly the hyperlink map's capacity with linked cells.
        'fill: for x in 0..usize::from(page.size.cols) {
            for y in 0..usize::from(page.size.rows) {
                let rac = page.get_row_and_cell(x, y);
                // SAFETY: the pointers belong to this page.
                unsafe {
                    rac.cell.write(Cell::init(42));
                    page.set_hyperlink(rac.row, rac.cell, hyperlink_id).unwrap();
                    page.hyperlink_set.use_ref(page.memory, hyperlink_id);
                }
                if page.hyperlink_count() == hyperlink_cap {
                    break 'fill;
                }
            }
        }
        assert_eq!(page.hyperlink_count(), page.hyperlink_capacity());

        // Clone the full page.
        let mut page2 = Page::init(page.capacity).unwrap();
        page2
            .clone_from(&page, 0, usize::from(page.size.rows))
            .unwrap();
        assert_eq!(page2.hyperlink_count(), page.hyperlink_count());

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from_graphemes() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init(y as u32 + 1));
                page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            }
        }

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2
            .clone_from(&page, 0, usize::from(page.size.rows))
            .unwrap();

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(y as u32 + 1, (*rac.cell).codepoint());
                assert!((*rac.row).grapheme());
                assert!((*rac.cell).has_grapheme());
                assert_eq!(&[0x0A], page2.lookup_grapheme(rac.cell).unwrap());
            }
        }

        // Clearing the source must not affect the clone.
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                page.clear_grapheme(rac.cell);
                page.update_row_grapheme_flag(rac.row);
                rac.cell.write(Cell::init(0));
            }
        }
        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(y as u32 + 1, (*rac.cell).codepoint());
                assert_eq!(&[0x0A], page2.lookup_grapheme(rac.cell).unwrap());
            }
        }
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            assert_eq!(0, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_from_frees_dst_graphemes() {
        // The source has cells but no graphemes.
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for y in 0..usize::from(page.capacity.rows) {
            let rac = page.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(y as u32 + 1)) };
        }

        // The destination starts with graphemes on every row.
        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init(y as u32 + 1));
                page2.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            }
        }

        page2
            .clone_from(&page, 0, usize::from(page.size.rows))
            .unwrap();

        for y in 0..usize::from(page2.capacity.rows) {
            let rac = page2.get_row_and_cell(1, y);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(y as u32 + 1, (*rac.cell).codepoint());
                assert!(!(*rac.row).grapheme());
                assert!(!(*rac.cell).has_grapheme());
            }
        }
        assert_eq!(0, page2.grapheme_count());

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_row_from_partial() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2.clone_partial_row_from(&page, 0, 0, 2, 8).unwrap();

        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 0);
            let expected = if (2..8).contains(&x) { x as u32 + 1 } else { 0 };
            // SAFETY: the pointers belong to this page.
            assert_eq!(expected, unsafe { (*rac.cell).codepoint() });
        }

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_row_from_partial_grapheme_in_non_copied_source_region() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }
        for x in [0, 9] {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap() };
        }
        assert_eq!(2, page.grapheme_count());

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2.clone_partial_row_from(&page, 0, 0, 2, 8).unwrap();

        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 0);
            let expected = if (2..8).contains(&x) { x as u32 + 1 } else { 0 };
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(expected, (*rac.cell).codepoint());
                assert!(!(*rac.cell).has_grapheme());
            }
        }
        let rac = page2.get_row_and_cell(9, 0);
        // SAFETY: the pointers belong to this page.
        assert!(!unsafe { (*rac.row).grapheme() });
        assert_eq!(0, page2.grapheme_count());

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_row_from_partial_grapheme_in_non_copied_dest_region() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }
        assert_eq!(0, page.grapheme_count());

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(0xBB)) };
        }
        for x in [0, 9] {
            let rac = page2.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { page2.append_grapheme(rac.row, rac.cell, 0x0A).unwrap() };
        }

        page2.clone_partial_row_from(&page, 0, 0, 2, 8).unwrap();

        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 0);
            let expected = if (2..8).contains(&x) {
                x as u32 + 1
            } else {
                0xBB
            };
            // SAFETY: the pointers belong to this page.
            assert_eq!(expected, unsafe { (*rac.cell).codepoint() });
        }
        let rac = page2.get_row_and_cell(9, 0);
        // SAFETY: the pointers belong to this page.
        assert!(unsafe { (*rac.row).grapheme() });
        assert_eq!(2, page2.grapheme_count());

        page2.deinit();
        page.deinit();
    }

    fn add_test_hyperlink(page: &mut Page) -> hyperlink::Id {
        let entry = hyperlink::PageEntry {
            id: hyperlink::PageEntryId::Implicit(0),
            uri: OffsetSlice::default(),
        };
        let context = hyperlink::SetContext {
            memory: page.memory,
            string_alloc: Some(&mut page.string_alloc as *mut _),
            src_memory: None,
        };
        // SAFETY: the set was initialized over this page's memory.
        unsafe {
            page.hyperlink_set
                .add_context(page.memory, entry, context)
                .unwrap()
        }
    }

    #[test]
    fn page_clone_row_from_partial_hyperlink_copy() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let hyperlink_id = add_test_hyperlink(&mut page);

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }
        {
            let rac = page.get_row_and_cell(7, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { page.set_hyperlink(rac.row, rac.cell, hyperlink_id) }.unwrap();
        }
        assert_eq!(1, page.hyperlink_count());

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2.clone_partial_row_from(&page, 1, 0, 2, 8).unwrap();

        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 1);
            let expected = if (2..8).contains(&x) { x as u32 + 1 } else { 0 };
            // SAFETY: the pointers belong to this page.
            assert_eq!(expected, unsafe { (*rac.cell).codepoint() });
        }
        {
            let rac = page2.get_row_and_cell(7, 1);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert!((*rac.row).hyperlink());
                assert!((*rac.cell).is_hyperlink());
            }
        }
        assert_eq!(1, page2.hyperlink_count());
        assert_eq!(1, page.hyperlink_count());

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_clone_row_from_partial_hyperlink_omit() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let hyperlink_id = add_test_hyperlink(&mut page);

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { rac.cell.write(Cell::init(x as u32 + 1)) };
        }
        {
            let rac = page.get_row_and_cell(7, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { page.set_hyperlink(rac.row, rac.cell, hyperlink_id) }.unwrap();
        }
        assert_eq!(1, page.hyperlink_count());

        let mut page2 = Page::init(test_capacity(10, 10, 8)).unwrap();
        page2.clone_partial_row_from(&page, 1, 0, 2, 6).unwrap();

        for x in 0..usize::from(page2.size.cols) {
            let rac = page2.get_row_and_cell(x, 1);
            let expected = if (2..6).contains(&x) { x as u32 + 1 } else { 0 };
            // SAFETY: the pointers belong to this page.
            assert_eq!(expected, unsafe { (*rac.cell).codepoint() });
        }
        {
            let rac = page2.get_row_and_cell(7, 1);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert!(!(*rac.row).hyperlink());
                assert!(!(*rac.cell).is_hyperlink());
            }
        }
        assert_eq!(0, page2.hyperlink_count());
        assert_eq!(1, page.hyperlink_count());

        page2.deinit();
        page.deinit();
    }

    #[test]
    fn page_verify_integrity_graphemes_good() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init(x as u32 + 1));
                page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            }
        }

        assert_eq!(Ok(()), page.verify_integrity());

        page.deinit();
    }

    #[test]
    fn page_verify_integrity_grapheme_row_not_marked() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init(x as u32 + 1));
                page.append_grapheme(rac.row, rac.cell, 0x0A).unwrap();
            }
        }

        // Invalidate the page by unmarking the row.
        unsafe { (*page.get_row(0)).set_grapheme(false) };

        assert_eq!(
            Err(IntegrityError::UnmarkedGraphemeRow),
            page.verify_integrity()
        );

        page.deinit();
    }

    #[test]
    fn page_verify_integrity_styles_good() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        let mut style = style::Style::DEFAULT;
        style.set_bold(true);
        // SAFETY: the set was initialized over this page's memory.
        let id = unsafe { page.styles.add(page.memory, style) }.unwrap();

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                (*rac.row).set_styled(true);
                let mut cell = Cell::init(x as u32 + 1);
                cell.set_style_id(id);
                rac.cell.write(cell);
                page.styles.use_ref(page.memory, id);
            }
        }

        // Balance the reference taken by `add`.
        unsafe { page.styles.release(page.memory, id) };

        assert_eq!(Ok(()), page.verify_integrity());

        page.deinit();
    }

    #[test]
    fn page_verify_integrity_styles_ref_count_mismatch() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        let mut style = style::Style::DEFAULT;
        style.set_bold(true);
        // SAFETY: the set was initialized over this page's memory.
        let id = unsafe { page.styles.add(page.memory, style) }.unwrap();

        for x in 0..usize::from(page.size.cols) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                (*rac.row).set_styled(true);
                let mut cell = Cell::init(x as u32 + 1);
                cell.set_style_id(id);
                rac.cell.write(cell);
                page.styles.use_ref(page.memory, id);
            }
        }

        // Balance `add`, then drop one more reference.
        unsafe {
            page.styles.release(page.memory, id);
            page.styles.release(page.memory, id);
        }

        assert_eq!(
            Err(IntegrityError::MismatchedStyleRef),
            page.verify_integrity()
        );

        page.deinit();
    }

    #[test]
    fn page_verify_integrity_zero_rows() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        page.size.rows = 0;
        assert_eq!(Err(IntegrityError::ZeroRowCount), page.verify_integrity());
        page.deinit();
    }

    #[test]
    fn page_verify_integrity_zero_cols() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        page.size.cols = 0;
        assert_eq!(Err(IntegrityError::ZeroColCount), page.verify_integrity());
        page.deinit();
    }

    #[test]
    fn page_verify_integrity_blank_row_with_content() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // An empty row may be marked blank.
        unsafe { (*page.get_row(0)).set_blank(true) };
        assert_eq!(Ok(()), page.verify_integrity());

        // A row with content may not.
        let rac = page.get_row_and_cell(3, 0);
        // SAFETY: the pointers belong to this page.
        unsafe { rac.cell.write(Cell::init('A' as u32)) };
        assert_eq!(
            Err(IntegrityError::BlankRowHasContent),
            page.verify_integrity()
        );

        page.deinit();
    }

    #[test]
    fn page_exact_row_capacity_empty_rows() {
        let page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // SAFETY: the row range is in bounds.
        let exact = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(10, exact.cols);
        assert_eq!(5, exact.rows);
        assert_eq!(0, exact.styles);
        assert_eq!(0, exact.grapheme_bytes);
        assert_eq!(0, exact.hyperlink_bytes);
        assert_eq!(0, exact.string_bytes);

        let mut page = page;
        page.deinit();
    }

    fn clone_rows_exact(page: &mut Page, y_start: usize, y_end: usize) {
        // SAFETY: the range is in bounds.
        let cap = unsafe { page.exact_row_capacity(y_start, y_end) };
        let mut cloned = Page::init(cap).unwrap();
        for y in 0..(y_end - y_start) {
            cloned.clone_row_from(page, y, y_start + y).unwrap();
        }
        // SAFETY: the range is in bounds.
        assert_eq!(cap, unsafe {
            cloned.exact_row_capacity(0, y_end - y_start)
        });
        cloned.deinit();
    }

    #[test]
    fn page_exact_row_capacity_styles() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // SAFETY: the row range is in bounds.
        assert_eq!(0, unsafe { page.exact_row_capacity(0, 5) }.styles);

        let mut style1 = style::Style::DEFAULT;
        style1.set_bold(true);
        // SAFETY: the set was initialized over this page's memory.
        let style1_id = unsafe { page.styles.add(page.memory, style1) }.unwrap();
        {
            let rac = page.get_row_and_cell(0, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                (*rac.row).set_styled(true);
                (*rac.cell).set_style_id(style1_id);
            }
        }

        // SAFETY: the row range is in bounds.
        let cap_one = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(style::Set::capacity_for_count(1) as u16, cap_one.styles);

        // The same style on another cell does not change the capacity.
        {
            let rac = page.get_row_and_cell(1, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { (*rac.cell).set_style_id(style1_id) };
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            cap_one.styles,
            unsafe { page.exact_row_capacity(0, 5) }.styles
        );

        // A different style increases it.
        let mut style2 = style::Style::DEFAULT;
        style2.set_italic(true);
        // SAFETY: the set was initialized over this page's memory.
        let style2_id = unsafe { page.styles.add(page.memory, style2) }.unwrap();
        {
            let rac = page.get_row_and_cell(2, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { (*rac.cell).set_style_id(style2_id) };
        }
        // SAFETY: the row range is in bounds.
        let cap_two = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(style::Set::capacity_for_count(2) as u16, cap_two.styles);
        assert!(cap_two.styles > cap_one.styles);

        // A style outside the range is not counted.
        let mut style3 = style::Style::DEFAULT;
        style3.set_strikethrough(true);
        // SAFETY: the set was initialized over this page's memory.
        let style3_id = unsafe { page.styles.add(page.memory, style3) }.unwrap();
        {
            let rac = page.get_row_and_cell(0, 7);
            // SAFETY: the pointers belong to this page.
            unsafe {
                (*rac.row).set_styled(true);
                (*rac.cell).set_style_id(style3_id);
            }
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            cap_two.styles,
            unsafe { page.exact_row_capacity(0, 5) }.styles
        );
        // SAFETY: the row range is in bounds.
        assert_eq!(
            style::Set::capacity_for_count(3) as u16,
            unsafe { page.exact_row_capacity(0, 10) }.styles
        );

        clone_rows_exact(&mut page, 0, 5);
        page.deinit();
    }

    #[test]
    fn page_exact_row_capacity_grapheme_bytes() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();

        // SAFETY: the row range is in bounds.
        assert_eq!(0, unsafe { page.exact_row_capacity(0, 5) }.grapheme_bytes);

        // One codepoint rounds up to one chunk.
        {
            let rac = page.get_row_and_cell(0, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('a' as u32));
                page.append_grapheme(rac.row, rac.cell, 0x0301).unwrap();
            }
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            GRAPHEME_CHUNK,
            unsafe { page.exact_row_capacity(0, 5) }.grapheme_bytes as usize
        );

        // A second grapheme sums.
        {
            let rac = page.get_row_and_cell(1, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('e' as u32));
                page.append_grapheme(rac.row, rac.cell, 0x0300).unwrap();
            }
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            GRAPHEME_CHUNK * 2,
            unsafe { page.exact_row_capacity(0, 5) }.grapheme_bytes as usize
        );

        // Three codepoints still fit in one chunk.
        {
            let rac = page.get_row_and_cell(2, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('o' as u32));
                page.append_grapheme(rac.row, rac.cell, 0x0301).unwrap();
                page.append_grapheme(rac.row, rac.cell, 0x0302).unwrap();
                page.append_grapheme(rac.row, rac.cell, 0x0303).unwrap();
            }
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            GRAPHEME_CHUNK * 3,
            unsafe { page.exact_row_capacity(0, 5) }.grapheme_bytes as usize
        );

        // A grapheme outside the range is not counted.
        {
            let rac = page.get_row_and_cell(0, 7);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('x' as u32));
                page.append_grapheme(rac.row, rac.cell, 0x0304).unwrap();
            }
        }
        // SAFETY: the row range is in bounds.
        assert_eq!(
            GRAPHEME_CHUNK * 3,
            unsafe { page.exact_row_capacity(0, 5) }.grapheme_bytes as usize
        );
        // SAFETY: the row range is in bounds.
        assert_eq!(
            GRAPHEME_CHUNK * 4,
            unsafe { page.exact_row_capacity(0, 10) }.grapheme_bytes as usize
        );

        clone_rows_exact(&mut page, 0, 5);
        page.deinit();
    }

    #[test]
    fn page_exact_row_capacity_grapheme_bytes_larger_than_chunk() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let rac = page.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init('a' as u32));
            for i in 0..6 {
                page.append_grapheme(rac.row, rac.cell, 0x0300 + i).unwrap();
            }
        }

        // Six codepoints = 24 bytes, rounded up to two chunks.
        // SAFETY: the row range is in bounds.
        let cap = unsafe { page.exact_row_capacity(0, 1) };
        assert_eq!(32, cap.grapheme_bytes);

        let mut cloned = Page::init(cap).unwrap();
        cloned.clone_row_from(&page, 0, 0).unwrap();
        // SAFETY: the row range is in bounds.
        assert_eq!(cap, unsafe { cloned.exact_row_capacity(0, 1) });

        cloned.deinit();
        page.deinit();
    }

    #[test]
    fn page_exact_row_capacity_hyperlinks() {
        let mut page = Page::init(Capacity {
            cols: 10,
            rows: 10,
            styles: 8,
            hyperlink_bytes: (32 * hyperlink::SET_ITEM_SIZE) as u16,
            hyperlink_cells: 64,
            grapheme_bytes: GRAPHEME_BYTES_DEFAULT as u32,
            string_bytes: 512,
        })
        .unwrap();

        // SAFETY: the row range is in bounds.
        let empty = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(0, empty.hyperlink_bytes);
        assert_eq!(0, empty.string_bytes);

        let link1 = hyperlink::Hyperlink {
            id: hyperlink::HyperlinkId::Implicit(1),
            uri: b"https://example.com".to_vec(),
        };
        let id1 = page.insert_hyperlink(&link1).unwrap();
        {
            let rac = page.get_row_and_cell(0, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.set_hyperlink(rac.row, rac.cell, id1).unwrap();
            }
        }

        // SAFETY: the row range is in bounds.
        let one = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(
            (hyperlink::Set::capacity_for_count(1) * hyperlink::SET_ITEM_SIZE) as u16,
            one.hyperlink_bytes
        );
        assert_eq!(STRING_CHUNK as u32, one.string_bytes);

        // The same link on another cell changes neither count.
        {
            let rac = page.get_row_and_cell(1, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.hyperlink_set.use_ref(page.memory, id1);
                page.set_hyperlink(rac.row, rac.cell, id1).unwrap();
            }
        }
        // SAFETY: the row range is in bounds.
        let same = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(one.hyperlink_bytes, same.hyperlink_bytes);
        assert_eq!(one.string_bytes, same.string_bytes);

        // A second link with an explicit ID adds both strings.
        let link2 = hyperlink::Hyperlink {
            id: hyperlink::HyperlinkId::Explicit(b"my-link-id".to_vec()),
            uri: b"https://other.example.org/path".to_vec(),
        };
        let id2 = page.insert_hyperlink(&link2).unwrap();
        {
            let rac = page.get_row_and_cell(2, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.set_hyperlink(rac.row, rac.cell, id2).unwrap();
            }
        }

        // SAFETY: the row range is in bounds.
        let two = unsafe { page.exact_row_capacity(0, 5) };
        assert_eq!(
            (hyperlink::Set::capacity_for_count(2) * hyperlink::SET_ITEM_SIZE) as u16,
            two.hyperlink_bytes
        );
        assert_eq!(STRING_CHUNK as u32 * 3, two.string_bytes);

        page.deinit();
    }

    #[test]
    fn page_move_cells_clears_blank_on_the_destination_row() {
        let mut page = Page::init(test_capacity(10, 10, 8)).unwrap();
        let src = page.get_row_and_cell(0, 0);
        // SAFETY: the pointers belong to this page.
        unsafe { src.cell.write(Cell::init('A' as u32)) };

        let dst = page.get_row(1);
        unsafe { (*dst).set_blank(true) };

        // SAFETY: the rows belong to this page and the range is in bounds.
        unsafe { page.move_cells(src.row, 0, dst, 2, 3) };
        assert!(!unsafe { (*dst).blank() });
        assert_eq!(Ok(()), page.verify_integrity());

        page.deinit();
    }

    #[test]
    fn page_clone_row_from_partial_keeps_blank_only_if_both_parts_are_blank() {
        let mut src = Page::init(test_capacity(10, 10, 8)).unwrap();
        let mut dst = Page::init(test_capacity(10, 10, 8)).unwrap();

        // Both blank: the result is blank.
        unsafe {
            (*src.get_row(0)).set_blank(true);
            (*dst.get_row(0)).set_blank(true);
        }
        dst.clone_partial_row_from(&src, 0, 0, 2, 8).unwrap();
        assert!(unsafe { (*dst.get_row(0)).blank() });

        // The copied part has content: the result is not blank.
        let rac = src.get_row_and_cell(4, 1);
        // SAFETY: the pointers belong to this page.
        unsafe {
            rac.cell.write(Cell::init('A' as u32));
            (*dst.get_row(1)).set_blank(true);
        }
        dst.clone_partial_row_from(&src, 1, 1, 2, 8).unwrap();
        assert!(!unsafe { (*dst.get_row(1)).blank() });

        // The kept part may have content: the result is not blank.
        unsafe { (*src.get_row(2)).set_blank(true) };
        dst.clone_partial_row_from(&src, 2, 2, 2, 8).unwrap();
        assert!(!unsafe { (*dst.get_row(2)).blank() });

        dst.deinit();
        src.deinit();
    }

    #[test]
    fn page_insert_hyperlink_reclaims_dead_ids_once_ids_run_out() {
        let mut page = Page::init(Capacity {
            cols: 20,
            rows: 1,
            styles: 8,
            hyperlink_bytes: (16 * hyperlink::SET_ITEM_SIZE) as u16,
            hyperlink_cells: HYPERLINK_CELLS_DEFAULT as u16,
            grapheme_bytes: GRAPHEME_BYTES_DEFAULT as u32,
            string_bytes: 1024,
        })
        .unwrap();

        // Hand out every ID, one link per cell. Every link has an explicit
        // ID, so it owns two strings of equal length.
        let n = page.hyperlink_set.capacity() - 1;
        let mut ids: [hyperlink::Id; 32] = [0; 32];
        for (x, id_slot) in ids.iter_mut().take(n).enumerate() {
            let uri = format!("https://example.com/{x:02}");
            let link_id = format!("a{x:02}");
            *id_slot = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Explicit(link_id.into_bytes()),
                    uri: uri.as_bytes().to_vec(),
                })
                .unwrap();
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                rac.cell.write(Cell::init('X' as u32));
                page.set_hyperlink(rac.row, rac.cell, *id_slot).unwrap();
            }
        }
        assert_eq!(n + 1, usize::from(page.hyperlink_set.next_id));
        // SAFETY: the allocator was initialized over this page's memory.
        let link_bytes = unsafe { page.string_alloc.used_bytes(page.memory) } / n;

        // Clear the even cells. Their items are dead but still in the table;
        // the last cell keeps its link so `add` can't just free IDs from the
        // end.
        for x in (0..n).step_by(2) {
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe { page.clear_hyperlink(rac.cell) };
        }
        // SAFETY: the allocator was initialized over this page's memory.
        let strings_used = unsafe { page.string_alloc.used_bytes(page.memory) };

        // New links reuse dead IDs; removing a dead item frees both of its
        // strings, so string memory never grows.
        for x in (0..8).step_by(2) {
            let uri = format!("https://example.org/{x:02}");
            let link_id = format!("b{x:02}");
            let id = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Explicit(link_id.into_bytes()),
                    uri: uri.as_bytes().to_vec(),
                })
                .unwrap();
            let rac = page.get_row_and_cell(x, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                page.set_hyperlink(rac.row, rac.cell, id).unwrap();
                let stored = page.hyperlink_set.get(page.memory, id);
                assert_eq!(uri.as_bytes(), stored.uri.slice(page.memory));
                assert!(page.string_alloc.used_bytes(page.memory) <= strings_used);
            }
        }

        // Live links' strings were not freed.
        // SAFETY: the allocator was initialized over this page's memory.
        assert!(
            unsafe { page.string_alloc.used_bytes(page.memory) }
                >= page.hyperlink_set.count() * link_bytes
        );

        // Cells that kept their links still have the same ID and URI.
        for cx in (0..n).step_by(2).map(|x| x + 1) {
            let rac = page.get_row_and_cell(cx, 0);
            // SAFETY: the pointers belong to this page.
            unsafe {
                assert_eq!(Some(ids[cx]), page.lookup_hyperlink(rac.cell));
                let uri = format!("https://example.com/{cx:02}");
                let stored = page.hyperlink_set.get(page.memory, ids[cx]);
                assert_eq!(uri.as_bytes(), stored.uri.slice(page.memory));
            }
        }

        page.deinit();
    }

    #[test]
    fn page_layout_avoids_double_rounding_hyperlink_map_capacity() {
        let layout = Page::layout(Capacity {
            cols: 1,
            rows: 1,
            hyperlink_cells: 48,
            ..Capacity::default()
        });

        // 48 usable entries at the 80% load factor need 60 raw slots, which
        // round once to 64. Rounding the request first would allocate 128.
        assert_eq!(64, layout.hyperlink_map_layout.capacity);
    }

    #[test]
    fn page_layout_sizes_hyperlink_map_and_set_independently() {
        // Many linked cells with few unique links: a large map, a small set.
        {
            let page = Page::init(Capacity {
                cols: 10,
                rows: 10,
                hyperlink_bytes: (2 * hyperlink::SET_ITEM_SIZE) as u16,
                hyperlink_cells: 4000,
                ..Capacity::default()
            })
            .unwrap();

            assert!(page.hyperlink_capacity() >= 4000);
            assert!(page.hyperlink_set.capacity() <= 2);
            let layout = Page::layout(page.capacity);
            assert!(
                layout.hyperlink_set_layout.total_size < layout.hyperlink_map_layout.total_size
            );

            let mut page = page;
            page.deinit();
        }

        // Many unique links on few cells: a large set, a small map.
        {
            let page = Page::init(Capacity {
                cols: 10,
                rows: 10,
                hyperlink_bytes: (512 * hyperlink::SET_ITEM_SIZE) as u16,
                hyperlink_cells: 8,
                ..Capacity::default()
            })
            .unwrap();

            assert!(page.hyperlink_set.capacity() >= 400);
            assert!(page.hyperlink_capacity() >= 8);
            assert!(page.hyperlink_capacity() < 64);

            let mut page = page;
            page.deinit();
        }

        // The default capacity still has room for 64 linked cells, which is
        // 80 raw slots rounded up to 128.
        {
            let layout = Page::layout(Capacity {
                cols: 1,
                rows: 1,
                ..Capacity::default()
            });
            assert_eq!(128, layout.hyperlink_map_layout.capacity);
        }

        // A zero map with a non-zero set and the reverse both lay out.
        {
            let no_map = Page::layout(Capacity {
                cols: 1,
                rows: 1,
                hyperlink_cells: 0,
                ..Capacity::default()
            });
            assert_eq!(0, no_map.hyperlink_map_layout.capacity);
            assert!(no_map.hyperlink_set_layout.total_size > 0);

            let no_set = Page::layout(Capacity {
                cols: 1,
                rows: 1,
                hyperlink_bytes: 0,
                ..Capacity::default()
            });
            assert_eq!(128, no_set.hyperlink_map_layout.capacity);
        }
    }
}
