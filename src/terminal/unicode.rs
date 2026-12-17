//! Unicode width, grapheme cluster, case folding, and ASCII tables.
//!
//! This is a port of `uucode`'s `ascii.zig`, `grapheme.zig`, and the
//! `CaseFoldingFull`, `EmojiData`, `GraphemeBreakDerived`, and `Wcwidth`
//! components in `components.zig`, which is the Unicode implementation
//! Ghostty uses. The tables are generated from the same Unicode 18.0.0 data
//! files and stored here as sorted, non-overlapping ranges with a
//! binary-search lookup:
//!
//! - `ucd/auxiliary/GraphemeBreakProperty.txt`
//! - `ucd/CaseFolding.txt`
//! - `ucd/DerivedCoreProperties.txt` (`Default_Ignorable_Code_Point` and
//!   `InCB`)
//! - `ucd/emoji/emoji-data.txt` (including `Emoji_Presentation`)
//! - `ucd/emoji/emoji-variation-sequences.txt`
//! - `ucd/extracted/DerivedEastAsianWidth.txt`
//! - `ucd/UnicodeData.txt`
//!
//! # Divergence from Ghostty
//!
//! - `uucode` generates multi-stage lookup tables at build time. This port
//!   commits the results as sorted range tables (and, for full case folding,
//!   a sorted entry table plus a codepoint pool) and looks them up with a
//!   binary search. Terminal widths are indexed at compile time from those
//!   same ranges. The values are identical.
//! - [`cluster_width`] takes an explicit slice of code points instead of
//!   advancing `uucode`'s grapheme iterator. It reproduces the iterator's
//!   `is_break` and [`BreakState`] bookkeeping internally.
//! - [`utf8_width`] takes a `&str`, so its input is always valid UTF-8. The
//!   lossy replacement behavior of `uucode`'s UTF-8 iterator for invalid
//!   input is therefore not reproduced.
//! - `uucode`'s generated `get` functions take a `u21`. Here the lookup
//!   functions take a `u32`; code points above `U+10FFFF` get the table
//!   defaults ([`GraphemeBreak::other`], width one, no emoji presentation,
//!   and a case folding of just the code point itself).
//! - [`ascii`] takes `u32` like the rest of this module. `uucode`'s
//!   `ascii.zig` takes a `u21`, but every function is a pure range or bit
//!   test, so the results are identical for all `u32` inputs.
//! - [`grapheme_break_no_control`] delegates to [`grapheme_break`]. The
//!   no-control property set has no `control`, `cr`, or `lf` variants, so
//!   rules GB3, GB4, and GB5 of the full state machine can never fire and the
//!   result is identical to `computeGraphemeBreakNoControl`.
//!
//! The emoji modifier behavior deliberately matches `uucode`'s tailored
//! grapheme clusters, not UAX #29: an emoji modifier is only treated as
//! zero-width/extend after an emoji modifier base (see the `isExtend` comment
//! in `grapheme.zig`).

/// ASCII character classification and case conversion.
///
/// This mirrors `uucode`'s `ascii.zig` with `u32` code points. Every function
/// is a pure range or bit test; code points outside `0..=0x7F` are not
/// ASCII and are left unchanged by [`to_upper`] and [`to_lower`].
pub mod ascii {
    /// Whether the code point is alphanumeric: `A-Z`, `a-z`, or `0-9`.
    pub const fn is_alphanumeric(c: u32) -> bool {
        matches!(c, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A)
    }

    /// Whether the code point is alphabetic: `A-Z` or `a-z`.
    pub const fn is_alphabetic(c: u32) -> bool {
        matches!(c, 0x41..=0x5A | 0x61..=0x7A)
    }

    /// Whether the code point is a control character.
    ///
    /// This matches `uucode`'s `isControl`, which tests `c <= 0x1F` or
    /// `c == 0x7F` rather than restricting the input to ASCII first.
    pub const fn is_control(c: u32) -> bool {
        c <= 0x1F || c == 0x7F
    }

    /// Whether the code point is a digit: `0-9`.
    pub const fn is_digit(c: u32) -> bool {
        matches!(c, 0x30..=0x39)
    }

    /// Whether the code point is a lowercase letter: `a-z`.
    pub const fn is_lower(c: u32) -> bool {
        matches!(c, 0x61..=0x7A)
    }

    /// Whether the code point is printable ASCII, including space.
    pub const fn is_print(c: u32) -> bool {
        is_ascii(c) && !is_control(c)
    }

    /// Whether the code point is ASCII whitespace: space, tab, or `LF`-`CR`.
    pub const fn is_whitespace(c: u32) -> bool {
        matches!(c, 0x20 | 0x09..=0x0D)
    }

    /// Whether the code point is an uppercase letter: `A-Z`.
    pub const fn is_upper(c: u32) -> bool {
        matches!(c, 0x41..=0x5A)
    }

    /// Whether the code point is a hexadecimal digit: `A-F`, `a-f`, or `0-9`.
    pub const fn is_hex(c: u32) -> bool {
        matches!(c, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66)
    }

    /// Whether the code point is a 7-bit ASCII character.
    pub const fn is_ascii(c: u32) -> bool {
        c < 128
    }

    /// Uppercases the code point, returning it unchanged if it is not a
    /// lowercase ASCII letter.
    pub fn to_upper(c: u32) -> u32 {
        let mask = u32::from(is_lower(c)) << 5;
        c ^ mask
    }

    /// Lowercases the code point, returning it unchanged if it is not an
    /// uppercase ASCII letter.
    pub fn to_lower(c: u32) -> u32 {
        let mask = u32::from(is_upper(c)) << 5;
        c | mask
    }
}

/// A merged grapheme break property value.
///
/// This mirrors `uucode`'s `types.GraphemeBreak`, which is the merged
/// property computed by `GraphemeBreakDerived::build`, so the variant names
/// are kept in `snake_case` for correspondence with the Zig source.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GraphemeBreak {
    /// `Other`
    other,
    /// `Control`
    control,
    /// `Prepend`
    prepend,
    /// `CR`
    cr,
    /// `LF`
    lf,
    /// `Regional_Indicator`
    regional_indicator,
    /// `SpacingMark`
    spacing_mark,
    /// `L`
    l,
    /// `V`
    v,
    /// `T`
    t,
    /// `LV`
    lv,
    /// `LVT`
    lvt,
    /// `ZWJ`
    zwj,
    /// `Extend` with `InCB=None` (U+200C)
    zwnj,
    /// `Extended_Pictographic`
    extended_pictographic,
    /// `Emoji_Modifier_Base`
    emoji_modifier_base,
    /// `Emoji_Modifier`
    emoji_modifier,
    /// `InCB=Extend` (`Extend` without `ZWJ`)
    indic_conjunct_break_extend,
    /// `InCB=Linker` with `Grapheme_Cluster_Break=Extend`
    indic_conjunct_break_linker_extend,
    /// `InCB=Linker` with `Grapheme_Cluster_Break=Other`
    indic_conjunct_break_linker_other,
    /// `InCB=Consonant`
    indic_conjunct_break_consonant,
}

/// A grapheme break property value with the control variants folded into
/// [`GraphemeBreakNoControl::other`].
///
/// This mirrors `uucode`'s `types.GraphemeBreakNoControl`.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GraphemeBreakNoControl {
    /// `Other`
    other,
    /// `Prepend`
    prepend,
    /// `Regional_Indicator`
    regional_indicator,
    /// `SpacingMark`
    spacing_mark,
    /// `L`
    l,
    /// `V`
    v,
    /// `T`
    t,
    /// `LV`
    lv,
    /// `LVT`
    lvt,
    /// `ZWJ`
    zwj,
    /// `Extend` with `InCB=None` (U+200C)
    zwnj,
    /// `Extended_Pictographic`
    extended_pictographic,
    /// `Emoji_Modifier_Base`
    emoji_modifier_base,
    /// `Emoji_Modifier`
    emoji_modifier,
    /// `InCB=Extend` (`Extend` without `ZWJ`)
    indic_conjunct_break_extend,
    /// `InCB=Linker` with `Grapheme_Cluster_Break=Extend`
    indic_conjunct_break_linker_extend,
    /// `InCB=Linker` with `Grapheme_Cluster_Break=Other`
    indic_conjunct_break_linker_other,
    /// `InCB=Consonant`
    indic_conjunct_break_consonant,
}

impl GraphemeBreakNoControl {
    /// Fold a merged property value into the no-control property.
    const fn from_merged(gb: GraphemeBreak) -> Self {
        match gb {
            GraphemeBreak::other
            | GraphemeBreak::control
            | GraphemeBreak::cr
            | GraphemeBreak::lf => Self::other,
            GraphemeBreak::prepend => Self::prepend,
            GraphemeBreak::regional_indicator => Self::regional_indicator,
            GraphemeBreak::spacing_mark => Self::spacing_mark,
            GraphemeBreak::l => Self::l,
            GraphemeBreak::v => Self::v,
            GraphemeBreak::t => Self::t,
            GraphemeBreak::lv => Self::lv,
            GraphemeBreak::lvt => Self::lvt,
            GraphemeBreak::zwj => Self::zwj,
            GraphemeBreak::zwnj => Self::zwnj,
            GraphemeBreak::extended_pictographic => Self::extended_pictographic,
            GraphemeBreak::emoji_modifier_base => Self::emoji_modifier_base,
            GraphemeBreak::emoji_modifier => Self::emoji_modifier,
            GraphemeBreak::indic_conjunct_break_extend => Self::indic_conjunct_break_extend,
            GraphemeBreak::indic_conjunct_break_linker_extend => {
                Self::indic_conjunct_break_linker_extend
            }
            GraphemeBreak::indic_conjunct_break_linker_other => {
                Self::indic_conjunct_break_linker_other
            }
            GraphemeBreak::indic_conjunct_break_consonant => Self::indic_conjunct_break_consonant,
        }
    }

    /// Convert back to the merged property value.
    const fn to_merged(self) -> GraphemeBreak {
        match self {
            Self::other => GraphemeBreak::other,
            Self::prepend => GraphemeBreak::prepend,
            Self::regional_indicator => GraphemeBreak::regional_indicator,
            Self::spacing_mark => GraphemeBreak::spacing_mark,
            Self::l => GraphemeBreak::l,
            Self::v => GraphemeBreak::v,
            Self::t => GraphemeBreak::t,
            Self::lv => GraphemeBreak::lv,
            Self::lvt => GraphemeBreak::lvt,
            Self::zwj => GraphemeBreak::zwj,
            Self::zwnj => GraphemeBreak::zwnj,
            Self::extended_pictographic => GraphemeBreak::extended_pictographic,
            Self::emoji_modifier_base => GraphemeBreak::emoji_modifier_base,
            Self::emoji_modifier => GraphemeBreak::emoji_modifier,
            Self::indic_conjunct_break_extend => GraphemeBreak::indic_conjunct_break_extend,
            Self::indic_conjunct_break_linker_extend => {
                GraphemeBreak::indic_conjunct_break_linker_extend
            }
            Self::indic_conjunct_break_linker_other => {
                GraphemeBreak::indic_conjunct_break_linker_other
            }
            Self::indic_conjunct_break_consonant => GraphemeBreak::indic_conjunct_break_consonant,
        }
    }
}

/// The base state carried by [`BreakState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Base {
    /// No multi-code-point sequence is in progress.
    #[default]
    Default,
    /// An extended pictographic sequence is in progress.
    ExtendedPictographic,
    /// A regional indicator sequence is in progress.
    RegionalIndicator,
}

/// State carried across successive grapheme break computations.
///
/// This mirrors `uucode`'s `BreakState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BreakState {
    /// Whether the preceding code points are an InCB linker sequence.
    pub after_linker: bool,
    /// The current sequence base.
    pub base: Base,
}

fn is_indic_conjunct_break_extend(gb: GraphemeBreak) -> bool {
    gb == GraphemeBreak::indic_conjunct_break_extend || gb == GraphemeBreak::zwj
}

fn is_indic_conjunct_break_linker(gb: GraphemeBreak) -> bool {
    gb == GraphemeBreak::indic_conjunct_break_linker_extend
        || gb == GraphemeBreak::indic_conjunct_break_linker_other
}

fn is_extend(gb: GraphemeBreak) -> bool {
    gb == GraphemeBreak::zwnj
        || gb == GraphemeBreak::indic_conjunct_break_extend
        || gb == GraphemeBreak::indic_conjunct_break_linker_extend
}

fn is_extended_pictographic(gb: GraphemeBreak) -> bool {
    gb == GraphemeBreak::extended_pictographic || gb == GraphemeBreak::emoji_modifier_base
}

const fn is_sequence_continuation(gb: GraphemeBreak) -> bool {
    matches!(
        gb,
        GraphemeBreak::indic_conjunct_break_extend
            | GraphemeBreak::indic_conjunct_break_linker_extend
            | GraphemeBreak::zwnj
            | GraphemeBreak::zwj
            | GraphemeBreak::extended_pictographic
            | GraphemeBreak::emoji_modifier_base
            | GraphemeBreak::emoji_modifier
    )
}

/// Compute whether a grapheme cluster boundary exists between `prev` and
/// `cur`, updating `state`.
///
/// This is a direct port of `computeGraphemeBreak`; it returns `true` when the
/// boundary is a break. The first code point of a string is implicitly
/// preceded by a break and does not need a call.
pub fn grapheme_break(prev: GraphemeBreak, cur: GraphemeBreak, state: &mut BreakState) -> bool {
    // Whether the next flag is set depends only on the input, not on the
    // rules below, which only read `after_linker` and only write `base`.
    let after_linker = is_indic_conjunct_break_linker(prev)
        || (state.after_linker && is_indic_conjunct_break_extend(prev));
    state.after_linker = after_linker && is_indic_conjunct_break_extend(cur);

    // Set state back to default when `prev` or `cur` is not expected in
    // sequence.
    match state.base {
        Base::RegionalIndicator => {
            if prev != GraphemeBreak::regional_indicator || cur != GraphemeBreak::regional_indicator
            {
                state.base = Base::Default;
            }
        }
        Base::ExtendedPictographic => {
            // Keep state if in possibly valid sequence.
            if !is_sequence_continuation(prev) {
                state.base = Base::Default;
            }
            if !is_sequence_continuation(cur) {
                state.base = Base::Default;
            }
        }
        Base::Default => {}
    }

    // GB3: CR x LF
    if prev == GraphemeBreak::cr && cur == GraphemeBreak::lf {
        return false;
    }

    // GB4: Control
    if matches!(
        prev,
        GraphemeBreak::control | GraphemeBreak::cr | GraphemeBreak::lf
    ) {
        return true;
    }

    // GB5: Control
    if matches!(
        cur,
        GraphemeBreak::control | GraphemeBreak::cr | GraphemeBreak::lf
    ) {
        return true;
    }

    // GB6: L x (L | V | LV | VT)
    if prev == GraphemeBreak::l
        && matches!(
            cur,
            GraphemeBreak::l | GraphemeBreak::v | GraphemeBreak::lv | GraphemeBreak::lvt
        )
    {
        return false;
    }

    // GB7: (LV | V) x (V | T)
    if matches!(prev, GraphemeBreak::lv | GraphemeBreak::v)
        && matches!(cur, GraphemeBreak::v | GraphemeBreak::t)
    {
        return false;
    }

    // GB8: (LVT | T) x T
    if matches!(prev, GraphemeBreak::lvt | GraphemeBreak::t) && cur == GraphemeBreak::t {
        return false;
    }

    // Handle GB9 (Extend | ZWJ) later, since it can also match the start of
    // GB9c (Indic) and GB11 (Emoji ZWJ).

    // GB9a: SpacingMark
    if cur == GraphemeBreak::spacing_mark {
        return false;
    }

    // GB9b: Prepend
    if prev == GraphemeBreak::prepend {
        return false;
    }

    // GB9c: InCB=Linker InCB=Extend* x InCB=Consonant
    if after_linker && cur == GraphemeBreak::indic_conjunct_break_consonant {
        state.base = Base::Default;
        return false;
    }

    // GB11: Emoji ZWJ sequence and Emoji modifier sequence
    if is_extended_pictographic(prev) {
        // Start of sequence.
        if is_extend(cur) || cur == GraphemeBreak::zwj {
            state.base = Base::ExtendedPictographic;
            return false;
        }

        // The `emoji_modifier_sequence` case is described in the comment for
        // `is_extend` above, from UTS #51.
        if prev == GraphemeBreak::emoji_modifier_base && cur == GraphemeBreak::emoji_modifier {
            state.base = Base::ExtendedPictographic;
            return false;
        }

        // Otherwise, not an emoji ZWJ sequence.
    } else if state.base == Base::ExtendedPictographic {
        // Continue or end sequence.
        if (is_extend(prev) || prev == GraphemeBreak::emoji_modifier)
            && (is_extend(cur) || cur == GraphemeBreak::zwj)
        {
            // Continue the extend* ZWJ sequence.
            return false;
        } else if prev == GraphemeBreak::zwj && is_extended_pictographic(cur) {
            // ZWJ ends the sequence.
            state.base = Base::Default;
            return false;
        } else {
            // Not a valid emoji ZWJ sequence.
            state.base = Base::Default;
        }
    }

    // GB12 and GB13: Regional Indicator
    if prev == GraphemeBreak::regional_indicator && cur == GraphemeBreak::regional_indicator {
        if state.base == Base::Default {
            state.base = Base::RegionalIndicator;
            return false;
        } else {
            state.base = Base::Default;
            return true;
        }
    }

    // GB9: x (Extend | ZWJ)
    if is_extend(cur) || cur == GraphemeBreak::zwj {
        return false;
    }

    // GB999: Otherwise, break everywhere.
    true
}

/// Compute whether a grapheme cluster boundary exists between `prev` and
/// `cur`, using the no-control property set.
///
/// This is equivalent to `computeGraphemeBreakNoControl`. See the module
/// documentation for why it can delegate to [`grapheme_break`].
pub fn grapheme_break_no_control(
    prev: GraphemeBreakNoControl,
    cur: GraphemeBreakNoControl,
    state: &mut BreakState,
) -> bool {
    grapheme_break(prev.to_merged(), cur.to_merged(), state)
}

/// Look up a code point's merged grapheme break property.
pub const fn grapheme_break_property(cp: u32) -> GraphemeBreak {
    range_value(GRAPHEME_BREAK, cp, GraphemeBreak::other)
}

/// Look up a code point's no-control grapheme break property.
pub const fn grapheme_break_property_no_control(cp: u32) -> GraphemeBreakNoControl {
    GraphemeBreakNoControl::from_merged(grapheme_break_property(cp))
}

/// The width in terminal cells of a code point standing alone.
///
/// This mirrors `wcwidth_standalone` from `Wcwidth::build`. It is the raw
/// Unicode width, which can be 0 for combining marks and 3 for U+2E3B.
/// Terminal layout uses [`width`] instead.
pub fn width_standalone(cp: u32) -> usize {
    usize::from(range_value(WCWIDTH_STANDALONE, cp, 1))
}

/// The width in terminal cells of a code point standing alone.
///
/// Terminal layout adjusts the raw Unicode width as follows:
///
/// - most zero-width-in-grapheme code points are width 0,
/// - emoji modifiers and prepend code points keep their standalone width,
/// - widths are clamped to 2.
pub fn width(cp: u32) -> usize {
    static WIDTHS: WidthTable = WidthTable::build();
    let Some(&block) = WIDTHS.index.get((cp >> 8) as usize) else {
        return 1;
    };
    let word = WIDTHS.blocks[usize::from(block)][((cp >> 5) & 7) as usize];
    ((word >> (2 * (cp & 31))) & 3) as usize
}

// Share the three uniform blocks. Only blocks containing range boundaries
// need their own storage. Each block packs 256 two-bit widths in 64 bytes.
struct WidthTable {
    index: [u8; 0x1100],
    blocks: [[u64; 8]; 128],
}

impl WidthTable {
    const fn build() -> Self {
        let mut table = Self {
            index: [1; 0x1100],
            blocks: [[0; 8]; 128],
        };
        table.blocks[1] = [0x5555_5555_5555_5555; 8];
        table.blocks[2] = [0xaaaa_aaaa_aaaa_aaaa; 8];
        let mut next = 3;
        let mut ranges = WCWIDTH_STANDALONE;
        while let Some((&(start, end, width), rest)) = ranges.split_first() {
            table.set(start, end, width, &mut next);
            ranges = rest;
        }
        let mut zero = WCWIDTH_ZERO_IN_GRAPHEME;
        while let Some((&(start, end), rest)) = zero.split_first() {
            table.set(start, end, 0, &mut next);
            zero = rest;
        }
        // These exceptions retain their standalone width inside zero ranges.
        let mut breaks = GRAPHEME_BREAK;
        while let Some((&(mut cp, end, property), rest)) = breaks.split_first() {
            if matches!(
                property,
                GraphemeBreak::emoji_modifier | GraphemeBreak::prepend
            ) {
                while cp <= end {
                    let width = range_value(WCWIDTH_STANDALONE, cp, 1);
                    table.set(cp, cp, width, &mut next);
                    cp += 1;
                }
            }
            breaks = rest;
        }
        table
    }

    const fn set(&mut self, mut cp: u32, end: u32, width: u8, next: &mut u8) {
        let width = if width > 2 { 2 } else { width };
        while cp <= end {
            let block = &mut self.index[(cp >> 8) as usize];
            if cp & 0xff == 0 && end - cp >= 255 {
                *block = width;
                cp += 256;
                continue;
            }
            if *block < 3 {
                self.blocks[*next as usize] = self.blocks[*block as usize];
                *block = *next;
                *next += 1;
            }
            let word = &mut self.blocks[*block as usize][((cp >> 5) & 7) as usize];
            let shift = 2 * (cp & 31);
            *word = (*word & !(3 << shift)) | ((width as u64) << shift);
            cp += 1;
        }
    }
}

/// Whether a code point is an emoji modifier.
///
/// This is derived from the merged grapheme property, matching the
/// `is_emoji_modifier` input used by Ghostty's `WidthComponent`.
pub fn is_emoji_modifier(cp: u32) -> bool {
    grapheme_break_property(cp) == GraphemeBreak::emoji_modifier
}

/// Whether a code point has width zero inside a multi-code-point grapheme
/// cluster.
///
/// This mirrors `wcwidth_zero_in_grapheme` from `Wcwidth::build`.
pub const fn zero_in_grapheme(cp: u32) -> bool {
    range_contains(WCWIDTH_ZERO_IN_GRAPHEME, cp)
}

/// Whether a code point is the base of an emoji variation sequence.
///
/// This mirrors `is_emoji_vs_base` from `EmojiVs`.
pub const fn is_emoji_vs_base(cp: u32) -> bool {
    range_contains(EMOJI_VS_BASE, cp)
}

/// Whether a code point is an emoji modifier base.
///
/// This mirrors `is_emoji_modifier_base` from `EmojiData`.
pub const fn is_emoji_modifier_base(cp: u32) -> bool {
    range_contains(EMOJI_MODIFIER_BASE, cp)
}

/// Whether a code point has the `Emoji_Presentation` property.
///
/// This mirrors `is_emoji_presentation` from `EmojiData`.
pub const fn is_emoji_presentation(cp: u32) -> bool {
    range_contains(EMOJI_PRESENTATION, cp)
}

/// An iterator over a single slice that mirrors `uucode`'s grapheme iterator.
///
/// Each returned flag says whether a cluster boundary follows the returned
/// code point, which is the meaning of `IteratorResult.is_break` in
/// `grapheme.zig`.
struct ClusterIter<'a> {
    cps: &'a [u32],
    index: usize,
    state: BreakState,
}

impl<'a> ClusterIter<'a> {
    fn next(&mut self) -> Option<(u32, bool)> {
        let cp = *self.cps.get(self.index)?;
        let is_break = match self.cps.get(self.index + 1) {
            Some(&next) => grapheme_break(
                grapheme_break_property(cp),
                grapheme_break_property(next),
                &mut self.state,
            ),
            None => true,
        };
        self.index += 1;
        Some((cp, is_break))
    }
}

/// The width in terminal cells of one grapheme cluster.
///
/// This mirrors `wcwidthNext` for a slice that is already known to be one
/// cluster. Emoji variation selectors, emoji modifiers, ZWJ sequences, and
/// regional indicator pairs are handled exactly as in `graphic.zig` /
/// `grapheme.zig`.
pub fn cluster_width(cps: &[u32]) -> usize {
    let mut it = ClusterIter {
        cps,
        index: 0,
        state: BreakState::default(),
    };

    let Some((first, first_break)) = it.next() else {
        return 0;
    };

    let standalone = width_standalone(first);
    if first_break {
        return standalone;
    }

    let mut total = if zero_in_grapheme(first) {
        0
    } else {
        standalone
    };
    let mut prev_cp = first;
    let mut prev_state = it.state;

    while let Some((cp, is_break)) = it.next() {
        match cp {
            0xFE0F => {
                if is_emoji_vs_base(prev_cp) {
                    total = 2;
                }
            }
            0xFE0E => {
                if is_emoji_vs_base(prev_cp) {
                    total = 1;
                }
            }
            0x200D => {
                if prev_state.base == Base::ExtendedPictographic && !is_break {
                    // Skip the emoji that follows the ZWJ; it does not add
                    // width to the cluster.
                    let (next_cp, next_break) = it.next().expect("ZWJ sequence continues");
                    if next_break {
                        break;
                    }
                    prev_cp = next_cp;
                    prev_state = it.state;
                    continue;
                }
            }
            0x1F3FB..=0x1F3FF => {
                total = 2;
            }
            _ => {
                if prev_state.base == Base::RegionalIndicator {
                    total = 2;
                } else if !zero_in_grapheme(cp) {
                    total += width_standalone(cp);
                }
            }
        }

        if is_break {
            break;
        }

        prev_cp = cp;
        prev_state = it.state;
    }

    total
}

/// The total width in terminal cells of all grapheme clusters in `s`.
///
/// This mirrors `utf8Wcwidth` / `wcwidthRemaining` over grapheme clusters. The
/// input is a `&str`, so it is always valid UTF-8.
pub fn utf8_width(s: &str) -> usize {
    let mut total = 0;
    let mut cluster = Vec::new();
    let mut state = BreakState::default();
    let mut prev: Option<GraphemeBreak> = None;

    for ch in s.chars() {
        let cp = ch as u32;
        let gb = grapheme_break_property(cp);
        if let Some(prev_gb) = prev
            && grapheme_break(prev_gb, gb, &mut state)
        {
            total += cluster_width(&cluster);
            cluster.clear();
        }
        cluster.push(cp);
        prev = Some(gb);
    }

    if !cluster.is_empty() {
        total += cluster_width(&cluster);
    }

    total
}

/// One full case folding result of one to three code points.
///
/// This mirrors the `case_folding_full` field built by `CaseFoldingFull` in
/// `components.zig`: a full (`F`) mapping when one exists, otherwise the
/// common (`C`) mapping, otherwise the code point itself. Simple (`S`) and
/// Turkic (`T`) mappings are never used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CaseFolding {
    cps: [u32; 3],
    len: u8,
}

impl CaseFolding {
    /// The folded code points.
    pub fn as_slice(&self) -> &[u32] {
        &self.cps[..usize::from(self.len)]
    }

    /// The number of folded code points.
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    /// Whether the mapping is empty.
    ///
    /// Full case folding always yields at least one code point, so this is
    /// always `false`; it exists for symmetry with [`CaseFolding::len`].
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterate over the folded code points.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.as_slice().iter().copied()
    }
}

impl<'a> IntoIterator for &'a CaseFolding {
    type Item = u32;
    type IntoIter = core::iter::Copied<core::slice::Iter<'a, u32>>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter().copied()
    }
}

/// The full case folding of a code point.
///
/// For a mapping of one code point this is the common (`C`) mapping when one
/// exists; otherwise the result is just `cp`. Code points above `U+10FFFF`
/// are not in the table and return `[cp]`, matching `uucode`'s
/// `max_code_point` guard.
pub fn case_folding_full(cp: u32) -> CaseFolding {
    let Some((offset, len)) = case_folding_full_entry(cp) else {
        return CaseFolding {
            cps: [cp, 0, 0],
            len: 1,
        };
    };

    let mut cps = [cp, 0, 0];
    let offset = offset as usize;
    let len = len as usize;
    cps[..len].copy_from_slice(&CASE_FOLDING_FULL_POOL[offset..offset + len]);
    CaseFolding {
        cps,
        len: len as u8,
    }
}

/// Look up the pool offset and length of a full case folding entry.
const fn case_folding_full_entry(cp: u32) -> Option<(u32, u8)> {
    let mut lo = 0;
    let mut hi = CASE_FOLDING_FULL.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (entry_cp, offset, len) = CASE_FOLDING_FULL[mid];
        if cp < entry_cp {
            hi = mid;
        } else if cp > entry_cp {
            lo = mid + 1;
        } else {
            return Some((offset, len));
        }
    }
    None
}

/// The per-codepoint properties Ghostty's terminal layout uses.
///
/// This mirrors `Properties` in `src/unicode/props.zig` and
/// `props_uucode.zig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Properties {
    /// Terminal width in cells: 0, 1, or 2.
    pub width: u8,
    /// Whether the code point contributes no width inside a cluster.
    pub width_zero_in_grapheme: bool,
    /// Grapheme break property with control variants folded to `other`.
    pub grapheme_break: GraphemeBreakNoControl,
    /// Whether the code point is the base of an emoji variation sequence.
    pub emoji_vs_base: bool,
}

impl Properties {
    /// Compare the layout-relevant fields.
    pub fn eql(self, other: Self) -> bool {
        self.width == other.width
            && self.width_zero_in_grapheme == other.width_zero_in_grapheme
            && self.grapheme_break == other.grapheme_break
            && self.emoji_vs_base == other.emoji_vs_base
    }
}

/// Look up the layout properties for a codepoint.
pub fn properties(cp: u32) -> Properties {
    if cp > 0x10FFFF {
        return Properties {
            width: 1,
            width_zero_in_grapheme: true,
            grapheme_break: GraphemeBreakNoControl::other,
            emoji_vs_base: false,
        };
    }

    Properties {
        width: width(cp) as u8,
        width_zero_in_grapheme: zero_in_grapheme(cp),
        grapheme_break: grapheme_break_property_no_control(cp),
        emoji_vs_base: is_emoji_vs_base(cp),
    }
}

/// The width change requested by a codepoint that continues a grapheme.
///
/// This mirrors `GraphemeWidthEffect` in `src/unicode/grapheme.zig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphemeWidthEffect {
    /// Do not append the codepoint; restore the break state.
    Ignore,
    /// Append the codepoint without changing the cluster width.
    NoChange,
    /// Make the cluster occupy two cells.
    Wide,
    /// Make the cluster occupy one cell.
    Narrow,
}

/// Returns the width effect of appending `cp` after `prev` inside a cluster.
///
/// The caller must already know there is no grapheme break between the two.
pub const fn grapheme_width_effect(prev: u32, cp: u32) -> GraphemeWidthEffect {
    if cp == 0xFE0F || cp == 0xFE0E {
        if !is_emoji_vs_base(prev) {
            return GraphemeWidthEffect::Ignore;
        }

        return match cp {
            0xFE0F => GraphemeWidthEffect::Wide,
            _ => GraphemeWidthEffect::Narrow,
        };
    }

    if !zero_in_grapheme(cp) {
        return GraphemeWidthEffect::Wide;
    }

    GraphemeWidthEffect::NoChange
}

/// The result of measuring the first grapheme cluster in a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphemeWidth {
    /// The number of codepoints consumed from the input.
    pub len: usize,
    /// The display width in terminal cells.
    pub width: u8,
}

/// Measure the first grapheme cluster in `cps` using terminal mode 2027 rules.
///
/// This mirrors `graphemeWidth` in `src/unicode/grapheme.zig`.
pub fn grapheme_width(cps: &[u32]) -> GraphemeWidth {
    if cps.is_empty() {
        return GraphemeWidth { len: 0, width: 0 };
    }

    let first = cps[0];
    if first > 0x10FFFF {
        return GraphemeWidth { len: 1, width: 1 };
    }

    let mut len = 1usize;
    let mut width = properties(first).width;
    let mut prev = first;
    let mut state = BreakState::default();

    while len < cps.len() {
        let cp = cps[len];
        if cp > 0x10FFFF {
            break;
        }

        let state_before = state;
        if grapheme_break_no_control(
            properties(prev).grapheme_break,
            properties(cp).grapheme_break,
            &mut state,
        ) {
            break;
        }

        match grapheme_width_effect(prev, cp) {
            GraphemeWidthEffect::Ignore => state = state_before,
            GraphemeWidthEffect::NoChange => prev = cp,
            GraphemeWidthEffect::Wide => {
                width = 2;
                prev = cp;
            }
            GraphemeWidthEffect::Narrow => {
                width = 1;
                prev = cp;
            }
        }

        len += 1;
    }

    GraphemeWidth { len, width }
}

/// Look up a value in a sorted, non-overlapping range table.
const fn range_value<T: Copy>(table: &[(u32, u32, T)], cp: u32, default: T) -> T {
    let mut lo = 0;
    let mut hi = table.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (start, end, value) = table[mid];
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            return value;
        }
    }
    default
}

/// Look up whether `cp` is in a sorted, non-overlapping range table.
const fn range_contains(table: &[(u32, u32)], cp: u32) -> bool {
    let mut lo = 0;
    let mut hi = table.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (start, end) = table[mid];
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Generated tables (Unicode 18.0.0).
//
// Grapheme break ranges omit `other`, width ranges omit the default of one,
// and the boolean tables list only the set ranges. Case folding stores only
// code points whose mapping differs from the code point itself.
// ---------------------------------------------------------------------------

const GRAPHEME_BREAK: &[(u32, u32, GraphemeBreak)] = &[
    (0x0000, 0x0009, GraphemeBreak::control),
    (0x000A, 0x000A, GraphemeBreak::lf),
    (0x000B, 0x000C, GraphemeBreak::control),
    (0x000D, 0x000D, GraphemeBreak::cr),
    (0x000E, 0x001F, GraphemeBreak::control),
    (0x007F, 0x009F, GraphemeBreak::control),
    (0x00A9, 0x00A9, GraphemeBreak::extended_pictographic),
    (0x00AD, 0x00AD, GraphemeBreak::control),
    (0x00AE, 0x00AE, GraphemeBreak::extended_pictographic),
    (0x0300, 0x036F, GraphemeBreak::indic_conjunct_break_extend),
    (0x0483, 0x0489, GraphemeBreak::indic_conjunct_break_extend),
    (0x0591, 0x05BD, GraphemeBreak::indic_conjunct_break_extend),
    (0x05BF, 0x05BF, GraphemeBreak::indic_conjunct_break_extend),
    (0x05C1, 0x05C2, GraphemeBreak::indic_conjunct_break_extend),
    (0x05C4, 0x05C5, GraphemeBreak::indic_conjunct_break_extend),
    (0x05C7, 0x05C9, GraphemeBreak::indic_conjunct_break_extend),
    (0x0600, 0x0605, GraphemeBreak::prepend),
    (0x0610, 0x061A, GraphemeBreak::indic_conjunct_break_extend),
    (0x061C, 0x061C, GraphemeBreak::control),
    (0x064B, 0x065F, GraphemeBreak::indic_conjunct_break_extend),
    (0x0670, 0x0670, GraphemeBreak::indic_conjunct_break_extend),
    (0x06D6, 0x06DC, GraphemeBreak::indic_conjunct_break_extend),
    (0x06DD, 0x06DD, GraphemeBreak::prepend),
    (0x06DF, 0x06E4, GraphemeBreak::indic_conjunct_break_extend),
    (0x06E7, 0x06E8, GraphemeBreak::indic_conjunct_break_extend),
    (0x06EA, 0x06ED, GraphemeBreak::indic_conjunct_break_extend),
    (0x070F, 0x070F, GraphemeBreak::prepend),
    (0x0711, 0x0711, GraphemeBreak::indic_conjunct_break_extend),
    (0x0730, 0x074A, GraphemeBreak::indic_conjunct_break_extend),
    (0x07A6, 0x07B0, GraphemeBreak::indic_conjunct_break_extend),
    (0x07EB, 0x07F3, GraphemeBreak::indic_conjunct_break_extend),
    (0x07FD, 0x07FD, GraphemeBreak::indic_conjunct_break_extend),
    (0x0816, 0x0819, GraphemeBreak::indic_conjunct_break_extend),
    (0x081B, 0x0823, GraphemeBreak::indic_conjunct_break_extend),
    (0x0825, 0x0827, GraphemeBreak::indic_conjunct_break_extend),
    (0x0829, 0x082D, GraphemeBreak::indic_conjunct_break_extend),
    (0x0859, 0x085B, GraphemeBreak::indic_conjunct_break_extend),
    (0x0890, 0x0891, GraphemeBreak::prepend),
    (0x0897, 0x089F, GraphemeBreak::indic_conjunct_break_extend),
    (0x08CA, 0x08E1, GraphemeBreak::indic_conjunct_break_extend),
    (0x08E2, 0x08E2, GraphemeBreak::prepend),
    (0x08E3, 0x0902, GraphemeBreak::indic_conjunct_break_extend),
    (0x0903, 0x0903, GraphemeBreak::spacing_mark),
    (
        0x0915,
        0x0939,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x093A, 0x093A, GraphemeBreak::indic_conjunct_break_extend),
    (0x093B, 0x093B, GraphemeBreak::spacing_mark),
    (0x093C, 0x093C, GraphemeBreak::indic_conjunct_break_extend),
    (0x093E, 0x0940, GraphemeBreak::spacing_mark),
    (0x0941, 0x0948, GraphemeBreak::indic_conjunct_break_extend),
    (0x0949, 0x094C, GraphemeBreak::spacing_mark),
    (
        0x094D,
        0x094D,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x094E, 0x094F, GraphemeBreak::spacing_mark),
    (0x0951, 0x0957, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0958,
        0x095F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0962, 0x0963, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0978,
        0x097F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0981, 0x0981, GraphemeBreak::indic_conjunct_break_extend),
    (0x0982, 0x0983, GraphemeBreak::spacing_mark),
    (
        0x0995,
        0x09A8,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x09AA,
        0x09B0,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x09B2,
        0x09B2,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x09B6,
        0x09B9,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x09BC, 0x09BC, GraphemeBreak::indic_conjunct_break_extend),
    (0x09BE, 0x09BE, GraphemeBreak::indic_conjunct_break_extend),
    (0x09BF, 0x09C0, GraphemeBreak::spacing_mark),
    (0x09C1, 0x09C4, GraphemeBreak::indic_conjunct_break_extend),
    (0x09C7, 0x09C8, GraphemeBreak::spacing_mark),
    (0x09CB, 0x09CC, GraphemeBreak::spacing_mark),
    (
        0x09CD,
        0x09CD,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x09D7, 0x09D7, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x09DC,
        0x09DD,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x09DF,
        0x09DF,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x09E2, 0x09E3, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x09F0,
        0x09F1,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x09FE, 0x09FE, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A01, 0x0A02, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A03, 0x0A03, GraphemeBreak::spacing_mark),
    (0x0A3C, 0x0A3C, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A3E, 0x0A40, GraphemeBreak::spacing_mark),
    (0x0A41, 0x0A42, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A47, 0x0A48, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A4B, 0x0A4D, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A51, 0x0A51, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A70, 0x0A71, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A75, 0x0A75, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A81, 0x0A82, GraphemeBreak::indic_conjunct_break_extend),
    (0x0A83, 0x0A83, GraphemeBreak::spacing_mark),
    (
        0x0A95,
        0x0AA8,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0AAA,
        0x0AB0,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0AB2,
        0x0AB3,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0AB5,
        0x0AB9,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0ABC, 0x0ABC, GraphemeBreak::indic_conjunct_break_extend),
    (0x0ABE, 0x0AC0, GraphemeBreak::spacing_mark),
    (0x0AC1, 0x0AC5, GraphemeBreak::indic_conjunct_break_extend),
    (0x0AC7, 0x0AC8, GraphemeBreak::indic_conjunct_break_extend),
    (0x0AC9, 0x0AC9, GraphemeBreak::spacing_mark),
    (0x0ACB, 0x0ACC, GraphemeBreak::spacing_mark),
    (
        0x0ACD,
        0x0ACD,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x0AE2, 0x0AE3, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0AF9,
        0x0AF9,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0AFA, 0x0AFF, GraphemeBreak::indic_conjunct_break_extend),
    (0x0B01, 0x0B01, GraphemeBreak::indic_conjunct_break_extend),
    (0x0B02, 0x0B03, GraphemeBreak::spacing_mark),
    (
        0x0B15,
        0x0B28,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0B2A,
        0x0B30,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0B32,
        0x0B33,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0B35,
        0x0B39,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0B3C, 0x0B3C, GraphemeBreak::indic_conjunct_break_extend),
    (0x0B3E, 0x0B3F, GraphemeBreak::indic_conjunct_break_extend),
    (0x0B40, 0x0B40, GraphemeBreak::spacing_mark),
    (0x0B41, 0x0B44, GraphemeBreak::indic_conjunct_break_extend),
    (0x0B47, 0x0B48, GraphemeBreak::spacing_mark),
    (0x0B4B, 0x0B4C, GraphemeBreak::spacing_mark),
    (
        0x0B4D,
        0x0B4D,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x0B53, 0x0B57, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0B5C,
        0x0B5D,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0B5F,
        0x0B5F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0B62, 0x0B63, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0B71,
        0x0B71,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0B82, 0x0B82, GraphemeBreak::indic_conjunct_break_extend),
    (0x0BBE, 0x0BBE, GraphemeBreak::indic_conjunct_break_extend),
    (0x0BBF, 0x0BBF, GraphemeBreak::spacing_mark),
    (0x0BC0, 0x0BC0, GraphemeBreak::indic_conjunct_break_extend),
    (0x0BC1, 0x0BC2, GraphemeBreak::spacing_mark),
    (0x0BC6, 0x0BC8, GraphemeBreak::spacing_mark),
    (0x0BCA, 0x0BCC, GraphemeBreak::spacing_mark),
    (0x0BCD, 0x0BCD, GraphemeBreak::indic_conjunct_break_extend),
    (0x0BD7, 0x0BD7, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C00, 0x0C00, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C01, 0x0C03, GraphemeBreak::spacing_mark),
    (0x0C04, 0x0C04, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0C15,
        0x0C28,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x0C2A,
        0x0C39,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0C3C, 0x0C3C, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C3E, 0x0C40, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C41, 0x0C44, GraphemeBreak::spacing_mark),
    (0x0C46, 0x0C48, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C4A, 0x0C4C, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0C4D,
        0x0C4D,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x0C55, 0x0C56, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x0C58,
        0x0C5A,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0C62, 0x0C63, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C81, 0x0C81, GraphemeBreak::indic_conjunct_break_extend),
    (0x0C82, 0x0C83, GraphemeBreak::spacing_mark),
    (0x0CBC, 0x0CBC, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CBE, 0x0CBE, GraphemeBreak::spacing_mark),
    (0x0CBF, 0x0CC0, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CC1, 0x0CC1, GraphemeBreak::spacing_mark),
    (0x0CC2, 0x0CC2, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CC3, 0x0CC4, GraphemeBreak::spacing_mark),
    (0x0CC6, 0x0CC8, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CCA, 0x0CCD, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CD5, 0x0CD6, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CE2, 0x0CE3, GraphemeBreak::indic_conjunct_break_extend),
    (0x0CF3, 0x0CF3, GraphemeBreak::spacing_mark),
    (0x0D00, 0x0D01, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D02, 0x0D03, GraphemeBreak::spacing_mark),
    (
        0x0D15,
        0x0D3A,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x0D3B, 0x0D3C, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D3E, 0x0D3E, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D3F, 0x0D40, GraphemeBreak::spacing_mark),
    (0x0D41, 0x0D44, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D46, 0x0D48, GraphemeBreak::spacing_mark),
    (0x0D4A, 0x0D4C, GraphemeBreak::spacing_mark),
    (
        0x0D4D,
        0x0D4D,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x0D4E, 0x0D4E, GraphemeBreak::prepend),
    (0x0D57, 0x0D57, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D62, 0x0D63, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D81, 0x0D81, GraphemeBreak::indic_conjunct_break_extend),
    (0x0D82, 0x0D83, GraphemeBreak::spacing_mark),
    (0x0DCA, 0x0DCA, GraphemeBreak::indic_conjunct_break_extend),
    (0x0DCF, 0x0DCF, GraphemeBreak::indic_conjunct_break_extend),
    (0x0DD0, 0x0DD1, GraphemeBreak::spacing_mark),
    (0x0DD2, 0x0DD4, GraphemeBreak::indic_conjunct_break_extend),
    (0x0DD6, 0x0DD6, GraphemeBreak::indic_conjunct_break_extend),
    (0x0DD8, 0x0DDE, GraphemeBreak::spacing_mark),
    (0x0DDF, 0x0DDF, GraphemeBreak::indic_conjunct_break_extend),
    (0x0DF2, 0x0DF3, GraphemeBreak::spacing_mark),
    (0x0E31, 0x0E31, GraphemeBreak::indic_conjunct_break_extend),
    (0x0E33, 0x0E33, GraphemeBreak::spacing_mark),
    (0x0E34, 0x0E3A, GraphemeBreak::indic_conjunct_break_extend),
    (0x0E47, 0x0E4E, GraphemeBreak::indic_conjunct_break_extend),
    (0x0EB1, 0x0EB1, GraphemeBreak::indic_conjunct_break_extend),
    (0x0EB3, 0x0EB3, GraphemeBreak::spacing_mark),
    (0x0EB4, 0x0EBC, GraphemeBreak::indic_conjunct_break_extend),
    (0x0EC8, 0x0ECE, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F18, 0x0F19, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F35, 0x0F35, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F37, 0x0F37, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F39, 0x0F39, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F3E, 0x0F3F, GraphemeBreak::spacing_mark),
    (0x0F71, 0x0F7E, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F7F, 0x0F7F, GraphemeBreak::spacing_mark),
    (0x0F80, 0x0F84, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F86, 0x0F87, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F8D, 0x0F97, GraphemeBreak::indic_conjunct_break_extend),
    (0x0F99, 0x0FBC, GraphemeBreak::indic_conjunct_break_extend),
    (0x0FC6, 0x0FC6, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1000,
        0x102A,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x102D, 0x1030, GraphemeBreak::indic_conjunct_break_extend),
    (0x1031, 0x1031, GraphemeBreak::spacing_mark),
    (0x1032, 0x1037, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1039,
        0x1039,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x103A, 0x103A, GraphemeBreak::indic_conjunct_break_extend),
    (0x103B, 0x103C, GraphemeBreak::spacing_mark),
    (0x103D, 0x103E, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x103F,
        0x103F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1050,
        0x1055,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1056, 0x1057, GraphemeBreak::spacing_mark),
    (0x1058, 0x1059, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x105A,
        0x105D,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x105E, 0x1060, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1061,
        0x1061,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1065,
        0x1066,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x106E,
        0x1070,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1071, 0x1074, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1075,
        0x1081,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1082, 0x1082, GraphemeBreak::indic_conjunct_break_extend),
    (0x1084, 0x1084, GraphemeBreak::spacing_mark),
    (0x1085, 0x1086, GraphemeBreak::indic_conjunct_break_extend),
    (0x108D, 0x108D, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x108E,
        0x108E,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x109D, 0x109D, GraphemeBreak::indic_conjunct_break_extend),
    (0x1100, 0x115F, GraphemeBreak::l),
    (0x1160, 0x11A7, GraphemeBreak::v),
    (0x11A8, 0x11FF, GraphemeBreak::t),
    (0x135D, 0x135F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1712, 0x1715, GraphemeBreak::indic_conjunct_break_extend),
    (0x1732, 0x1734, GraphemeBreak::indic_conjunct_break_extend),
    (0x1752, 0x1753, GraphemeBreak::indic_conjunct_break_extend),
    (0x1772, 0x1773, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1780,
        0x17B3,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x17B4, 0x17B5, GraphemeBreak::indic_conjunct_break_extend),
    (0x17B6, 0x17B6, GraphemeBreak::spacing_mark),
    (0x17B7, 0x17BD, GraphemeBreak::indic_conjunct_break_extend),
    (0x17BE, 0x17C5, GraphemeBreak::spacing_mark),
    (0x17C6, 0x17C6, GraphemeBreak::indic_conjunct_break_extend),
    (0x17C7, 0x17C8, GraphemeBreak::spacing_mark),
    (0x17C9, 0x17D1, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x17D2,
        0x17D2,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x17D3, 0x17D3, GraphemeBreak::indic_conjunct_break_extend),
    (0x17DD, 0x17DD, GraphemeBreak::indic_conjunct_break_extend),
    (0x180B, 0x180D, GraphemeBreak::indic_conjunct_break_extend),
    (0x180E, 0x180E, GraphemeBreak::control),
    (0x180F, 0x180F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1885, 0x1886, GraphemeBreak::indic_conjunct_break_extend),
    (0x18A9, 0x18A9, GraphemeBreak::indic_conjunct_break_extend),
    (0x1920, 0x1922, GraphemeBreak::indic_conjunct_break_extend),
    (0x1923, 0x1926, GraphemeBreak::spacing_mark),
    (0x1927, 0x1928, GraphemeBreak::indic_conjunct_break_extend),
    (0x1929, 0x192B, GraphemeBreak::spacing_mark),
    (0x1930, 0x1931, GraphemeBreak::spacing_mark),
    (0x1932, 0x1932, GraphemeBreak::indic_conjunct_break_extend),
    (0x1933, 0x1938, GraphemeBreak::spacing_mark),
    (0x1939, 0x193B, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A17, 0x1A18, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A19, 0x1A1A, GraphemeBreak::spacing_mark),
    (0x1A1B, 0x1A1B, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1A20,
        0x1A54,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1A55, 0x1A55, GraphemeBreak::spacing_mark),
    (0x1A56, 0x1A56, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A57, 0x1A57, GraphemeBreak::spacing_mark),
    (0x1A58, 0x1A5E, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1A60,
        0x1A60,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x1A62, 0x1A62, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A65, 0x1A6C, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A6D, 0x1A72, GraphemeBreak::spacing_mark),
    (0x1A73, 0x1A7C, GraphemeBreak::indic_conjunct_break_extend),
    (0x1A7F, 0x1A7F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1AB0, 0x1AF0, GraphemeBreak::indic_conjunct_break_extend),
    (0x1B00, 0x1B03, GraphemeBreak::indic_conjunct_break_extend),
    (0x1B04, 0x1B04, GraphemeBreak::spacing_mark),
    (
        0x1B0B,
        0x1B0C,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1B13,
        0x1B33,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1B34, 0x1B3D, GraphemeBreak::indic_conjunct_break_extend),
    (0x1B3E, 0x1B41, GraphemeBreak::spacing_mark),
    (0x1B42, 0x1B43, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1B44,
        0x1B44,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (
        0x1B45,
        0x1B4C,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1B6B, 0x1B73, GraphemeBreak::indic_conjunct_break_extend),
    (0x1B80, 0x1B81, GraphemeBreak::indic_conjunct_break_extend),
    (0x1B82, 0x1B82, GraphemeBreak::spacing_mark),
    (
        0x1B83,
        0x1BA0,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1BA1, 0x1BA1, GraphemeBreak::spacing_mark),
    (0x1BA2, 0x1BA5, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BA6, 0x1BA7, GraphemeBreak::spacing_mark),
    (0x1BA8, 0x1BAA, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1BAB,
        0x1BAB,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x1BAC, 0x1BAD, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1BAE,
        0x1BAF,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1BBB,
        0x1BBD,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x1BE6, 0x1BE6, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BE7, 0x1BE7, GraphemeBreak::spacing_mark),
    (0x1BE8, 0x1BE9, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BEA, 0x1BEC, GraphemeBreak::spacing_mark),
    (0x1BED, 0x1BED, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BEE, 0x1BEE, GraphemeBreak::spacing_mark),
    (0x1BEF, 0x1BF3, GraphemeBreak::indic_conjunct_break_extend),
    (0x1C24, 0x1C2B, GraphemeBreak::spacing_mark),
    (0x1C2C, 0x1C33, GraphemeBreak::indic_conjunct_break_extend),
    (0x1C34, 0x1C35, GraphemeBreak::spacing_mark),
    (0x1C36, 0x1C37, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CD0, 0x1CD2, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CD4, 0x1CE0, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CE1, 0x1CE1, GraphemeBreak::spacing_mark),
    (0x1CE2, 0x1CE8, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CED, 0x1CED, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CF4, 0x1CF4, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1CF5,
        0x1CF6,
        GraphemeBreak::indic_conjunct_break_linker_other,
    ),
    (0x1CF7, 0x1CF7, GraphemeBreak::spacing_mark),
    (0x1CF8, 0x1CF9, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DC0, 0x1DFF, GraphemeBreak::indic_conjunct_break_extend),
    (0x200B, 0x200B, GraphemeBreak::control),
    (0x200C, 0x200C, GraphemeBreak::zwnj),
    (0x200D, 0x200D, GraphemeBreak::zwj),
    (0x200E, 0x200F, GraphemeBreak::control),
    (0x2028, 0x202E, GraphemeBreak::control),
    (0x203C, 0x203C, GraphemeBreak::extended_pictographic),
    (0x2049, 0x2049, GraphemeBreak::extended_pictographic),
    (0x2060, 0x206F, GraphemeBreak::control),
    (0x20D0, 0x20F0, GraphemeBreak::indic_conjunct_break_extend),
    (0x2122, 0x2122, GraphemeBreak::extended_pictographic),
    (0x2139, 0x2139, GraphemeBreak::extended_pictographic),
    (0x2194, 0x2199, GraphemeBreak::extended_pictographic),
    (0x21A9, 0x21AA, GraphemeBreak::extended_pictographic),
    (0x231A, 0x231B, GraphemeBreak::extended_pictographic),
    (0x2328, 0x2328, GraphemeBreak::extended_pictographic),
    (0x23CF, 0x23CF, GraphemeBreak::extended_pictographic),
    (0x23E9, 0x23F3, GraphemeBreak::extended_pictographic),
    (0x23F8, 0x23FA, GraphemeBreak::extended_pictographic),
    (0x24C2, 0x24C2, GraphemeBreak::extended_pictographic),
    (0x25AA, 0x25AB, GraphemeBreak::extended_pictographic),
    (0x25B6, 0x25B6, GraphemeBreak::extended_pictographic),
    (0x25C0, 0x25C0, GraphemeBreak::extended_pictographic),
    (0x25FB, 0x25FE, GraphemeBreak::extended_pictographic),
    (0x2600, 0x2604, GraphemeBreak::extended_pictographic),
    (0x260E, 0x260E, GraphemeBreak::extended_pictographic),
    (0x2611, 0x2611, GraphemeBreak::extended_pictographic),
    (0x2614, 0x2615, GraphemeBreak::extended_pictographic),
    (0x2618, 0x2618, GraphemeBreak::extended_pictographic),
    (0x261D, 0x261D, GraphemeBreak::emoji_modifier_base),
    (0x2620, 0x2620, GraphemeBreak::extended_pictographic),
    (0x2622, 0x2623, GraphemeBreak::extended_pictographic),
    (0x2626, 0x2626, GraphemeBreak::extended_pictographic),
    (0x262A, 0x262A, GraphemeBreak::extended_pictographic),
    (0x262E, 0x262F, GraphemeBreak::extended_pictographic),
    (0x2638, 0x263A, GraphemeBreak::extended_pictographic),
    (0x2640, 0x2640, GraphemeBreak::extended_pictographic),
    (0x2642, 0x2642, GraphemeBreak::extended_pictographic),
    (0x2648, 0x2653, GraphemeBreak::extended_pictographic),
    (0x265F, 0x2660, GraphemeBreak::extended_pictographic),
    (0x2663, 0x2663, GraphemeBreak::extended_pictographic),
    (0x2665, 0x2666, GraphemeBreak::extended_pictographic),
    (0x2668, 0x2668, GraphemeBreak::extended_pictographic),
    (0x267B, 0x267B, GraphemeBreak::extended_pictographic),
    (0x267E, 0x267F, GraphemeBreak::extended_pictographic),
    (0x2692, 0x2697, GraphemeBreak::extended_pictographic),
    (0x2699, 0x2699, GraphemeBreak::extended_pictographic),
    (0x269B, 0x269C, GraphemeBreak::extended_pictographic),
    (0x26A0, 0x26A1, GraphemeBreak::extended_pictographic),
    (0x26A7, 0x26A7, GraphemeBreak::extended_pictographic),
    (0x26AA, 0x26AB, GraphemeBreak::extended_pictographic),
    (0x26B0, 0x26B1, GraphemeBreak::extended_pictographic),
    (0x26BD, 0x26BE, GraphemeBreak::extended_pictographic),
    (0x26C4, 0x26C5, GraphemeBreak::extended_pictographic),
    (0x26C8, 0x26C8, GraphemeBreak::extended_pictographic),
    (0x26CE, 0x26CF, GraphemeBreak::extended_pictographic),
    (0x26D1, 0x26D1, GraphemeBreak::extended_pictographic),
    (0x26D3, 0x26D4, GraphemeBreak::extended_pictographic),
    (0x26E9, 0x26EA, GraphemeBreak::extended_pictographic),
    (0x26F0, 0x26F5, GraphemeBreak::extended_pictographic),
    (0x26F7, 0x26F8, GraphemeBreak::extended_pictographic),
    (0x26F9, 0x26F9, GraphemeBreak::emoji_modifier_base),
    (0x26FA, 0x26FA, GraphemeBreak::extended_pictographic),
    (0x26FD, 0x26FD, GraphemeBreak::extended_pictographic),
    (0x2702, 0x2702, GraphemeBreak::extended_pictographic),
    (0x2705, 0x2705, GraphemeBreak::extended_pictographic),
    (0x2708, 0x2709, GraphemeBreak::extended_pictographic),
    (0x270A, 0x270D, GraphemeBreak::emoji_modifier_base),
    (0x270F, 0x270F, GraphemeBreak::extended_pictographic),
    (0x2712, 0x2712, GraphemeBreak::extended_pictographic),
    (0x2714, 0x2714, GraphemeBreak::extended_pictographic),
    (0x2716, 0x2716, GraphemeBreak::extended_pictographic),
    (0x271D, 0x271D, GraphemeBreak::extended_pictographic),
    (0x2721, 0x2721, GraphemeBreak::extended_pictographic),
    (0x2728, 0x2728, GraphemeBreak::extended_pictographic),
    (0x2733, 0x2734, GraphemeBreak::extended_pictographic),
    (0x2744, 0x2744, GraphemeBreak::extended_pictographic),
    (0x2747, 0x2747, GraphemeBreak::extended_pictographic),
    (0x274C, 0x274C, GraphemeBreak::extended_pictographic),
    (0x274E, 0x274E, GraphemeBreak::extended_pictographic),
    (0x2753, 0x2755, GraphemeBreak::extended_pictographic),
    (0x2757, 0x2757, GraphemeBreak::extended_pictographic),
    (0x2763, 0x2764, GraphemeBreak::extended_pictographic),
    (0x2795, 0x2797, GraphemeBreak::extended_pictographic),
    (0x27A1, 0x27A1, GraphemeBreak::extended_pictographic),
    (0x27B0, 0x27B0, GraphemeBreak::extended_pictographic),
    (0x27BF, 0x27BF, GraphemeBreak::extended_pictographic),
    (0x2934, 0x2935, GraphemeBreak::extended_pictographic),
    (0x2B05, 0x2B07, GraphemeBreak::extended_pictographic),
    (0x2B1B, 0x2B1C, GraphemeBreak::extended_pictographic),
    (0x2B50, 0x2B50, GraphemeBreak::extended_pictographic),
    (0x2B55, 0x2B55, GraphemeBreak::extended_pictographic),
    (0x2CEF, 0x2CF1, GraphemeBreak::indic_conjunct_break_extend),
    (0x2D7F, 0x2D7F, GraphemeBreak::indic_conjunct_break_extend),
    (0x2DE0, 0x2DFF, GraphemeBreak::indic_conjunct_break_extend),
    (0x302A, 0x302F, GraphemeBreak::indic_conjunct_break_extend),
    (0x3030, 0x3030, GraphemeBreak::extended_pictographic),
    (0x303D, 0x303D, GraphemeBreak::extended_pictographic),
    (0x3099, 0x309A, GraphemeBreak::indic_conjunct_break_extend),
    (0x3297, 0x3297, GraphemeBreak::extended_pictographic),
    (0x3299, 0x3299, GraphemeBreak::extended_pictographic),
    (0xA66F, 0xA672, GraphemeBreak::indic_conjunct_break_extend),
    (0xA674, 0xA67D, GraphemeBreak::indic_conjunct_break_extend),
    (0xA69E, 0xA69F, GraphemeBreak::indic_conjunct_break_extend),
    (0xA6F0, 0xA6F1, GraphemeBreak::indic_conjunct_break_extend),
    (0xA802, 0xA802, GraphemeBreak::indic_conjunct_break_extend),
    (0xA806, 0xA806, GraphemeBreak::indic_conjunct_break_extend),
    (0xA80B, 0xA80B, GraphemeBreak::indic_conjunct_break_extend),
    (0xA823, 0xA824, GraphemeBreak::spacing_mark),
    (0xA825, 0xA826, GraphemeBreak::indic_conjunct_break_extend),
    (0xA827, 0xA827, GraphemeBreak::spacing_mark),
    (0xA82C, 0xA82C, GraphemeBreak::indic_conjunct_break_extend),
    (0xA880, 0xA881, GraphemeBreak::spacing_mark),
    (0xA8B4, 0xA8C3, GraphemeBreak::spacing_mark),
    (0xA8C4, 0xA8C5, GraphemeBreak::indic_conjunct_break_extend),
    (0xA8E0, 0xA8F1, GraphemeBreak::indic_conjunct_break_extend),
    (0xA8FF, 0xA8FF, GraphemeBreak::indic_conjunct_break_extend),
    (0xA926, 0xA92D, GraphemeBreak::indic_conjunct_break_extend),
    (0xA947, 0xA951, GraphemeBreak::indic_conjunct_break_extend),
    (0xA952, 0xA952, GraphemeBreak::spacing_mark),
    (0xA953, 0xA953, GraphemeBreak::indic_conjunct_break_extend),
    (0xA960, 0xA97C, GraphemeBreak::l),
    (0xA980, 0xA982, GraphemeBreak::indic_conjunct_break_extend),
    (0xA983, 0xA983, GraphemeBreak::spacing_mark),
    (
        0xA989,
        0xA98B,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0xA98F,
        0xA9B2,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xA9B3, 0xA9B3, GraphemeBreak::indic_conjunct_break_extend),
    (0xA9B4, 0xA9B5, GraphemeBreak::spacing_mark),
    (0xA9B6, 0xA9B9, GraphemeBreak::indic_conjunct_break_extend),
    (0xA9BA, 0xA9BB, GraphemeBreak::spacing_mark),
    (0xA9BC, 0xA9BD, GraphemeBreak::indic_conjunct_break_extend),
    (0xA9BE, 0xA9BF, GraphemeBreak::spacing_mark),
    (
        0xA9C0,
        0xA9C0,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (
        0xA9E0,
        0xA9E4,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xA9E5, 0xA9E5, GraphemeBreak::indic_conjunct_break_extend),
    (
        0xA9E7,
        0xA9EF,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0xA9FA,
        0xA9FE,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xAA29, 0xAA2E, GraphemeBreak::indic_conjunct_break_extend),
    (0xAA2F, 0xAA30, GraphemeBreak::spacing_mark),
    (0xAA31, 0xAA32, GraphemeBreak::indic_conjunct_break_extend),
    (0xAA33, 0xAA34, GraphemeBreak::spacing_mark),
    (0xAA35, 0xAA36, GraphemeBreak::indic_conjunct_break_extend),
    (0xAA43, 0xAA43, GraphemeBreak::indic_conjunct_break_extend),
    (0xAA4C, 0xAA4C, GraphemeBreak::indic_conjunct_break_extend),
    (0xAA4D, 0xAA4D, GraphemeBreak::spacing_mark),
    (
        0xAA60,
        0xAA6F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0xAA71,
        0xAA73,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0xAA7A,
        0xAA7A,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xAA7C, 0xAA7C, GraphemeBreak::indic_conjunct_break_extend),
    (
        0xAA7E,
        0xAA7F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xAAB0, 0xAAB0, GraphemeBreak::indic_conjunct_break_extend),
    (0xAAB2, 0xAAB4, GraphemeBreak::indic_conjunct_break_extend),
    (0xAAB7, 0xAAB8, GraphemeBreak::indic_conjunct_break_extend),
    (0xAABE, 0xAABF, GraphemeBreak::indic_conjunct_break_extend),
    (0xAAC1, 0xAAC1, GraphemeBreak::indic_conjunct_break_extend),
    (
        0xAAE0,
        0xAAEA,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xAAEB, 0xAAEB, GraphemeBreak::spacing_mark),
    (0xAAEC, 0xAAED, GraphemeBreak::indic_conjunct_break_extend),
    (0xAAEE, 0xAAEF, GraphemeBreak::spacing_mark),
    (0xAAF5, 0xAAF5, GraphemeBreak::spacing_mark),
    (
        0xAAF6,
        0xAAF6,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (
        0xABC0,
        0xABDA,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0xABE3, 0xABE4, GraphemeBreak::spacing_mark),
    (0xABE5, 0xABE5, GraphemeBreak::indic_conjunct_break_extend),
    (0xABE6, 0xABE7, GraphemeBreak::spacing_mark),
    (0xABE8, 0xABE8, GraphemeBreak::indic_conjunct_break_extend),
    (0xABE9, 0xABEA, GraphemeBreak::spacing_mark),
    (0xABEC, 0xABEC, GraphemeBreak::spacing_mark),
    (0xABED, 0xABED, GraphemeBreak::indic_conjunct_break_extend),
    (0xAC00, 0xAC00, GraphemeBreak::lv),
    (0xAC01, 0xAC1B, GraphemeBreak::lvt),
    (0xAC1C, 0xAC1C, GraphemeBreak::lv),
    (0xAC1D, 0xAC37, GraphemeBreak::lvt),
    (0xAC38, 0xAC38, GraphemeBreak::lv),
    (0xAC39, 0xAC53, GraphemeBreak::lvt),
    (0xAC54, 0xAC54, GraphemeBreak::lv),
    (0xAC55, 0xAC6F, GraphemeBreak::lvt),
    (0xAC70, 0xAC70, GraphemeBreak::lv),
    (0xAC71, 0xAC8B, GraphemeBreak::lvt),
    (0xAC8C, 0xAC8C, GraphemeBreak::lv),
    (0xAC8D, 0xACA7, GraphemeBreak::lvt),
    (0xACA8, 0xACA8, GraphemeBreak::lv),
    (0xACA9, 0xACC3, GraphemeBreak::lvt),
    (0xACC4, 0xACC4, GraphemeBreak::lv),
    (0xACC5, 0xACDF, GraphemeBreak::lvt),
    (0xACE0, 0xACE0, GraphemeBreak::lv),
    (0xACE1, 0xACFB, GraphemeBreak::lvt),
    (0xACFC, 0xACFC, GraphemeBreak::lv),
    (0xACFD, 0xAD17, GraphemeBreak::lvt),
    (0xAD18, 0xAD18, GraphemeBreak::lv),
    (0xAD19, 0xAD33, GraphemeBreak::lvt),
    (0xAD34, 0xAD34, GraphemeBreak::lv),
    (0xAD35, 0xAD4F, GraphemeBreak::lvt),
    (0xAD50, 0xAD50, GraphemeBreak::lv),
    (0xAD51, 0xAD6B, GraphemeBreak::lvt),
    (0xAD6C, 0xAD6C, GraphemeBreak::lv),
    (0xAD6D, 0xAD87, GraphemeBreak::lvt),
    (0xAD88, 0xAD88, GraphemeBreak::lv),
    (0xAD89, 0xADA3, GraphemeBreak::lvt),
    (0xADA4, 0xADA4, GraphemeBreak::lv),
    (0xADA5, 0xADBF, GraphemeBreak::lvt),
    (0xADC0, 0xADC0, GraphemeBreak::lv),
    (0xADC1, 0xADDB, GraphemeBreak::lvt),
    (0xADDC, 0xADDC, GraphemeBreak::lv),
    (0xADDD, 0xADF7, GraphemeBreak::lvt),
    (0xADF8, 0xADF8, GraphemeBreak::lv),
    (0xADF9, 0xAE13, GraphemeBreak::lvt),
    (0xAE14, 0xAE14, GraphemeBreak::lv),
    (0xAE15, 0xAE2F, GraphemeBreak::lvt),
    (0xAE30, 0xAE30, GraphemeBreak::lv),
    (0xAE31, 0xAE4B, GraphemeBreak::lvt),
    (0xAE4C, 0xAE4C, GraphemeBreak::lv),
    (0xAE4D, 0xAE67, GraphemeBreak::lvt),
    (0xAE68, 0xAE68, GraphemeBreak::lv),
    (0xAE69, 0xAE83, GraphemeBreak::lvt),
    (0xAE84, 0xAE84, GraphemeBreak::lv),
    (0xAE85, 0xAE9F, GraphemeBreak::lvt),
    (0xAEA0, 0xAEA0, GraphemeBreak::lv),
    (0xAEA1, 0xAEBB, GraphemeBreak::lvt),
    (0xAEBC, 0xAEBC, GraphemeBreak::lv),
    (0xAEBD, 0xAED7, GraphemeBreak::lvt),
    (0xAED8, 0xAED8, GraphemeBreak::lv),
    (0xAED9, 0xAEF3, GraphemeBreak::lvt),
    (0xAEF4, 0xAEF4, GraphemeBreak::lv),
    (0xAEF5, 0xAF0F, GraphemeBreak::lvt),
    (0xAF10, 0xAF10, GraphemeBreak::lv),
    (0xAF11, 0xAF2B, GraphemeBreak::lvt),
    (0xAF2C, 0xAF2C, GraphemeBreak::lv),
    (0xAF2D, 0xAF47, GraphemeBreak::lvt),
    (0xAF48, 0xAF48, GraphemeBreak::lv),
    (0xAF49, 0xAF63, GraphemeBreak::lvt),
    (0xAF64, 0xAF64, GraphemeBreak::lv),
    (0xAF65, 0xAF7F, GraphemeBreak::lvt),
    (0xAF80, 0xAF80, GraphemeBreak::lv),
    (0xAF81, 0xAF9B, GraphemeBreak::lvt),
    (0xAF9C, 0xAF9C, GraphemeBreak::lv),
    (0xAF9D, 0xAFB7, GraphemeBreak::lvt),
    (0xAFB8, 0xAFB8, GraphemeBreak::lv),
    (0xAFB9, 0xAFD3, GraphemeBreak::lvt),
    (0xAFD4, 0xAFD4, GraphemeBreak::lv),
    (0xAFD5, 0xAFEF, GraphemeBreak::lvt),
    (0xAFF0, 0xAFF0, GraphemeBreak::lv),
    (0xAFF1, 0xB00B, GraphemeBreak::lvt),
    (0xB00C, 0xB00C, GraphemeBreak::lv),
    (0xB00D, 0xB027, GraphemeBreak::lvt),
    (0xB028, 0xB028, GraphemeBreak::lv),
    (0xB029, 0xB043, GraphemeBreak::lvt),
    (0xB044, 0xB044, GraphemeBreak::lv),
    (0xB045, 0xB05F, GraphemeBreak::lvt),
    (0xB060, 0xB060, GraphemeBreak::lv),
    (0xB061, 0xB07B, GraphemeBreak::lvt),
    (0xB07C, 0xB07C, GraphemeBreak::lv),
    (0xB07D, 0xB097, GraphemeBreak::lvt),
    (0xB098, 0xB098, GraphemeBreak::lv),
    (0xB099, 0xB0B3, GraphemeBreak::lvt),
    (0xB0B4, 0xB0B4, GraphemeBreak::lv),
    (0xB0B5, 0xB0CF, GraphemeBreak::lvt),
    (0xB0D0, 0xB0D0, GraphemeBreak::lv),
    (0xB0D1, 0xB0EB, GraphemeBreak::lvt),
    (0xB0EC, 0xB0EC, GraphemeBreak::lv),
    (0xB0ED, 0xB107, GraphemeBreak::lvt),
    (0xB108, 0xB108, GraphemeBreak::lv),
    (0xB109, 0xB123, GraphemeBreak::lvt),
    (0xB124, 0xB124, GraphemeBreak::lv),
    (0xB125, 0xB13F, GraphemeBreak::lvt),
    (0xB140, 0xB140, GraphemeBreak::lv),
    (0xB141, 0xB15B, GraphemeBreak::lvt),
    (0xB15C, 0xB15C, GraphemeBreak::lv),
    (0xB15D, 0xB177, GraphemeBreak::lvt),
    (0xB178, 0xB178, GraphemeBreak::lv),
    (0xB179, 0xB193, GraphemeBreak::lvt),
    (0xB194, 0xB194, GraphemeBreak::lv),
    (0xB195, 0xB1AF, GraphemeBreak::lvt),
    (0xB1B0, 0xB1B0, GraphemeBreak::lv),
    (0xB1B1, 0xB1CB, GraphemeBreak::lvt),
    (0xB1CC, 0xB1CC, GraphemeBreak::lv),
    (0xB1CD, 0xB1E7, GraphemeBreak::lvt),
    (0xB1E8, 0xB1E8, GraphemeBreak::lv),
    (0xB1E9, 0xB203, GraphemeBreak::lvt),
    (0xB204, 0xB204, GraphemeBreak::lv),
    (0xB205, 0xB21F, GraphemeBreak::lvt),
    (0xB220, 0xB220, GraphemeBreak::lv),
    (0xB221, 0xB23B, GraphemeBreak::lvt),
    (0xB23C, 0xB23C, GraphemeBreak::lv),
    (0xB23D, 0xB257, GraphemeBreak::lvt),
    (0xB258, 0xB258, GraphemeBreak::lv),
    (0xB259, 0xB273, GraphemeBreak::lvt),
    (0xB274, 0xB274, GraphemeBreak::lv),
    (0xB275, 0xB28F, GraphemeBreak::lvt),
    (0xB290, 0xB290, GraphemeBreak::lv),
    (0xB291, 0xB2AB, GraphemeBreak::lvt),
    (0xB2AC, 0xB2AC, GraphemeBreak::lv),
    (0xB2AD, 0xB2C7, GraphemeBreak::lvt),
    (0xB2C8, 0xB2C8, GraphemeBreak::lv),
    (0xB2C9, 0xB2E3, GraphemeBreak::lvt),
    (0xB2E4, 0xB2E4, GraphemeBreak::lv),
    (0xB2E5, 0xB2FF, GraphemeBreak::lvt),
    (0xB300, 0xB300, GraphemeBreak::lv),
    (0xB301, 0xB31B, GraphemeBreak::lvt),
    (0xB31C, 0xB31C, GraphemeBreak::lv),
    (0xB31D, 0xB337, GraphemeBreak::lvt),
    (0xB338, 0xB338, GraphemeBreak::lv),
    (0xB339, 0xB353, GraphemeBreak::lvt),
    (0xB354, 0xB354, GraphemeBreak::lv),
    (0xB355, 0xB36F, GraphemeBreak::lvt),
    (0xB370, 0xB370, GraphemeBreak::lv),
    (0xB371, 0xB38B, GraphemeBreak::lvt),
    (0xB38C, 0xB38C, GraphemeBreak::lv),
    (0xB38D, 0xB3A7, GraphemeBreak::lvt),
    (0xB3A8, 0xB3A8, GraphemeBreak::lv),
    (0xB3A9, 0xB3C3, GraphemeBreak::lvt),
    (0xB3C4, 0xB3C4, GraphemeBreak::lv),
    (0xB3C5, 0xB3DF, GraphemeBreak::lvt),
    (0xB3E0, 0xB3E0, GraphemeBreak::lv),
    (0xB3E1, 0xB3FB, GraphemeBreak::lvt),
    (0xB3FC, 0xB3FC, GraphemeBreak::lv),
    (0xB3FD, 0xB417, GraphemeBreak::lvt),
    (0xB418, 0xB418, GraphemeBreak::lv),
    (0xB419, 0xB433, GraphemeBreak::lvt),
    (0xB434, 0xB434, GraphemeBreak::lv),
    (0xB435, 0xB44F, GraphemeBreak::lvt),
    (0xB450, 0xB450, GraphemeBreak::lv),
    (0xB451, 0xB46B, GraphemeBreak::lvt),
    (0xB46C, 0xB46C, GraphemeBreak::lv),
    (0xB46D, 0xB487, GraphemeBreak::lvt),
    (0xB488, 0xB488, GraphemeBreak::lv),
    (0xB489, 0xB4A3, GraphemeBreak::lvt),
    (0xB4A4, 0xB4A4, GraphemeBreak::lv),
    (0xB4A5, 0xB4BF, GraphemeBreak::lvt),
    (0xB4C0, 0xB4C0, GraphemeBreak::lv),
    (0xB4C1, 0xB4DB, GraphemeBreak::lvt),
    (0xB4DC, 0xB4DC, GraphemeBreak::lv),
    (0xB4DD, 0xB4F7, GraphemeBreak::lvt),
    (0xB4F8, 0xB4F8, GraphemeBreak::lv),
    (0xB4F9, 0xB513, GraphemeBreak::lvt),
    (0xB514, 0xB514, GraphemeBreak::lv),
    (0xB515, 0xB52F, GraphemeBreak::lvt),
    (0xB530, 0xB530, GraphemeBreak::lv),
    (0xB531, 0xB54B, GraphemeBreak::lvt),
    (0xB54C, 0xB54C, GraphemeBreak::lv),
    (0xB54D, 0xB567, GraphemeBreak::lvt),
    (0xB568, 0xB568, GraphemeBreak::lv),
    (0xB569, 0xB583, GraphemeBreak::lvt),
    (0xB584, 0xB584, GraphemeBreak::lv),
    (0xB585, 0xB59F, GraphemeBreak::lvt),
    (0xB5A0, 0xB5A0, GraphemeBreak::lv),
    (0xB5A1, 0xB5BB, GraphemeBreak::lvt),
    (0xB5BC, 0xB5BC, GraphemeBreak::lv),
    (0xB5BD, 0xB5D7, GraphemeBreak::lvt),
    (0xB5D8, 0xB5D8, GraphemeBreak::lv),
    (0xB5D9, 0xB5F3, GraphemeBreak::lvt),
    (0xB5F4, 0xB5F4, GraphemeBreak::lv),
    (0xB5F5, 0xB60F, GraphemeBreak::lvt),
    (0xB610, 0xB610, GraphemeBreak::lv),
    (0xB611, 0xB62B, GraphemeBreak::lvt),
    (0xB62C, 0xB62C, GraphemeBreak::lv),
    (0xB62D, 0xB647, GraphemeBreak::lvt),
    (0xB648, 0xB648, GraphemeBreak::lv),
    (0xB649, 0xB663, GraphemeBreak::lvt),
    (0xB664, 0xB664, GraphemeBreak::lv),
    (0xB665, 0xB67F, GraphemeBreak::lvt),
    (0xB680, 0xB680, GraphemeBreak::lv),
    (0xB681, 0xB69B, GraphemeBreak::lvt),
    (0xB69C, 0xB69C, GraphemeBreak::lv),
    (0xB69D, 0xB6B7, GraphemeBreak::lvt),
    (0xB6B8, 0xB6B8, GraphemeBreak::lv),
    (0xB6B9, 0xB6D3, GraphemeBreak::lvt),
    (0xB6D4, 0xB6D4, GraphemeBreak::lv),
    (0xB6D5, 0xB6EF, GraphemeBreak::lvt),
    (0xB6F0, 0xB6F0, GraphemeBreak::lv),
    (0xB6F1, 0xB70B, GraphemeBreak::lvt),
    (0xB70C, 0xB70C, GraphemeBreak::lv),
    (0xB70D, 0xB727, GraphemeBreak::lvt),
    (0xB728, 0xB728, GraphemeBreak::lv),
    (0xB729, 0xB743, GraphemeBreak::lvt),
    (0xB744, 0xB744, GraphemeBreak::lv),
    (0xB745, 0xB75F, GraphemeBreak::lvt),
    (0xB760, 0xB760, GraphemeBreak::lv),
    (0xB761, 0xB77B, GraphemeBreak::lvt),
    (0xB77C, 0xB77C, GraphemeBreak::lv),
    (0xB77D, 0xB797, GraphemeBreak::lvt),
    (0xB798, 0xB798, GraphemeBreak::lv),
    (0xB799, 0xB7B3, GraphemeBreak::lvt),
    (0xB7B4, 0xB7B4, GraphemeBreak::lv),
    (0xB7B5, 0xB7CF, GraphemeBreak::lvt),
    (0xB7D0, 0xB7D0, GraphemeBreak::lv),
    (0xB7D1, 0xB7EB, GraphemeBreak::lvt),
    (0xB7EC, 0xB7EC, GraphemeBreak::lv),
    (0xB7ED, 0xB807, GraphemeBreak::lvt),
    (0xB808, 0xB808, GraphemeBreak::lv),
    (0xB809, 0xB823, GraphemeBreak::lvt),
    (0xB824, 0xB824, GraphemeBreak::lv),
    (0xB825, 0xB83F, GraphemeBreak::lvt),
    (0xB840, 0xB840, GraphemeBreak::lv),
    (0xB841, 0xB85B, GraphemeBreak::lvt),
    (0xB85C, 0xB85C, GraphemeBreak::lv),
    (0xB85D, 0xB877, GraphemeBreak::lvt),
    (0xB878, 0xB878, GraphemeBreak::lv),
    (0xB879, 0xB893, GraphemeBreak::lvt),
    (0xB894, 0xB894, GraphemeBreak::lv),
    (0xB895, 0xB8AF, GraphemeBreak::lvt),
    (0xB8B0, 0xB8B0, GraphemeBreak::lv),
    (0xB8B1, 0xB8CB, GraphemeBreak::lvt),
    (0xB8CC, 0xB8CC, GraphemeBreak::lv),
    (0xB8CD, 0xB8E7, GraphemeBreak::lvt),
    (0xB8E8, 0xB8E8, GraphemeBreak::lv),
    (0xB8E9, 0xB903, GraphemeBreak::lvt),
    (0xB904, 0xB904, GraphemeBreak::lv),
    (0xB905, 0xB91F, GraphemeBreak::lvt),
    (0xB920, 0xB920, GraphemeBreak::lv),
    (0xB921, 0xB93B, GraphemeBreak::lvt),
    (0xB93C, 0xB93C, GraphemeBreak::lv),
    (0xB93D, 0xB957, GraphemeBreak::lvt),
    (0xB958, 0xB958, GraphemeBreak::lv),
    (0xB959, 0xB973, GraphemeBreak::lvt),
    (0xB974, 0xB974, GraphemeBreak::lv),
    (0xB975, 0xB98F, GraphemeBreak::lvt),
    (0xB990, 0xB990, GraphemeBreak::lv),
    (0xB991, 0xB9AB, GraphemeBreak::lvt),
    (0xB9AC, 0xB9AC, GraphemeBreak::lv),
    (0xB9AD, 0xB9C7, GraphemeBreak::lvt),
    (0xB9C8, 0xB9C8, GraphemeBreak::lv),
    (0xB9C9, 0xB9E3, GraphemeBreak::lvt),
    (0xB9E4, 0xB9E4, GraphemeBreak::lv),
    (0xB9E5, 0xB9FF, GraphemeBreak::lvt),
    (0xBA00, 0xBA00, GraphemeBreak::lv),
    (0xBA01, 0xBA1B, GraphemeBreak::lvt),
    (0xBA1C, 0xBA1C, GraphemeBreak::lv),
    (0xBA1D, 0xBA37, GraphemeBreak::lvt),
    (0xBA38, 0xBA38, GraphemeBreak::lv),
    (0xBA39, 0xBA53, GraphemeBreak::lvt),
    (0xBA54, 0xBA54, GraphemeBreak::lv),
    (0xBA55, 0xBA6F, GraphemeBreak::lvt),
    (0xBA70, 0xBA70, GraphemeBreak::lv),
    (0xBA71, 0xBA8B, GraphemeBreak::lvt),
    (0xBA8C, 0xBA8C, GraphemeBreak::lv),
    (0xBA8D, 0xBAA7, GraphemeBreak::lvt),
    (0xBAA8, 0xBAA8, GraphemeBreak::lv),
    (0xBAA9, 0xBAC3, GraphemeBreak::lvt),
    (0xBAC4, 0xBAC4, GraphemeBreak::lv),
    (0xBAC5, 0xBADF, GraphemeBreak::lvt),
    (0xBAE0, 0xBAE0, GraphemeBreak::lv),
    (0xBAE1, 0xBAFB, GraphemeBreak::lvt),
    (0xBAFC, 0xBAFC, GraphemeBreak::lv),
    (0xBAFD, 0xBB17, GraphemeBreak::lvt),
    (0xBB18, 0xBB18, GraphemeBreak::lv),
    (0xBB19, 0xBB33, GraphemeBreak::lvt),
    (0xBB34, 0xBB34, GraphemeBreak::lv),
    (0xBB35, 0xBB4F, GraphemeBreak::lvt),
    (0xBB50, 0xBB50, GraphemeBreak::lv),
    (0xBB51, 0xBB6B, GraphemeBreak::lvt),
    (0xBB6C, 0xBB6C, GraphemeBreak::lv),
    (0xBB6D, 0xBB87, GraphemeBreak::lvt),
    (0xBB88, 0xBB88, GraphemeBreak::lv),
    (0xBB89, 0xBBA3, GraphemeBreak::lvt),
    (0xBBA4, 0xBBA4, GraphemeBreak::lv),
    (0xBBA5, 0xBBBF, GraphemeBreak::lvt),
    (0xBBC0, 0xBBC0, GraphemeBreak::lv),
    (0xBBC1, 0xBBDB, GraphemeBreak::lvt),
    (0xBBDC, 0xBBDC, GraphemeBreak::lv),
    (0xBBDD, 0xBBF7, GraphemeBreak::lvt),
    (0xBBF8, 0xBBF8, GraphemeBreak::lv),
    (0xBBF9, 0xBC13, GraphemeBreak::lvt),
    (0xBC14, 0xBC14, GraphemeBreak::lv),
    (0xBC15, 0xBC2F, GraphemeBreak::lvt),
    (0xBC30, 0xBC30, GraphemeBreak::lv),
    (0xBC31, 0xBC4B, GraphemeBreak::lvt),
    (0xBC4C, 0xBC4C, GraphemeBreak::lv),
    (0xBC4D, 0xBC67, GraphemeBreak::lvt),
    (0xBC68, 0xBC68, GraphemeBreak::lv),
    (0xBC69, 0xBC83, GraphemeBreak::lvt),
    (0xBC84, 0xBC84, GraphemeBreak::lv),
    (0xBC85, 0xBC9F, GraphemeBreak::lvt),
    (0xBCA0, 0xBCA0, GraphemeBreak::lv),
    (0xBCA1, 0xBCBB, GraphemeBreak::lvt),
    (0xBCBC, 0xBCBC, GraphemeBreak::lv),
    (0xBCBD, 0xBCD7, GraphemeBreak::lvt),
    (0xBCD8, 0xBCD8, GraphemeBreak::lv),
    (0xBCD9, 0xBCF3, GraphemeBreak::lvt),
    (0xBCF4, 0xBCF4, GraphemeBreak::lv),
    (0xBCF5, 0xBD0F, GraphemeBreak::lvt),
    (0xBD10, 0xBD10, GraphemeBreak::lv),
    (0xBD11, 0xBD2B, GraphemeBreak::lvt),
    (0xBD2C, 0xBD2C, GraphemeBreak::lv),
    (0xBD2D, 0xBD47, GraphemeBreak::lvt),
    (0xBD48, 0xBD48, GraphemeBreak::lv),
    (0xBD49, 0xBD63, GraphemeBreak::lvt),
    (0xBD64, 0xBD64, GraphemeBreak::lv),
    (0xBD65, 0xBD7F, GraphemeBreak::lvt),
    (0xBD80, 0xBD80, GraphemeBreak::lv),
    (0xBD81, 0xBD9B, GraphemeBreak::lvt),
    (0xBD9C, 0xBD9C, GraphemeBreak::lv),
    (0xBD9D, 0xBDB7, GraphemeBreak::lvt),
    (0xBDB8, 0xBDB8, GraphemeBreak::lv),
    (0xBDB9, 0xBDD3, GraphemeBreak::lvt),
    (0xBDD4, 0xBDD4, GraphemeBreak::lv),
    (0xBDD5, 0xBDEF, GraphemeBreak::lvt),
    (0xBDF0, 0xBDF0, GraphemeBreak::lv),
    (0xBDF1, 0xBE0B, GraphemeBreak::lvt),
    (0xBE0C, 0xBE0C, GraphemeBreak::lv),
    (0xBE0D, 0xBE27, GraphemeBreak::lvt),
    (0xBE28, 0xBE28, GraphemeBreak::lv),
    (0xBE29, 0xBE43, GraphemeBreak::lvt),
    (0xBE44, 0xBE44, GraphemeBreak::lv),
    (0xBE45, 0xBE5F, GraphemeBreak::lvt),
    (0xBE60, 0xBE60, GraphemeBreak::lv),
    (0xBE61, 0xBE7B, GraphemeBreak::lvt),
    (0xBE7C, 0xBE7C, GraphemeBreak::lv),
    (0xBE7D, 0xBE97, GraphemeBreak::lvt),
    (0xBE98, 0xBE98, GraphemeBreak::lv),
    (0xBE99, 0xBEB3, GraphemeBreak::lvt),
    (0xBEB4, 0xBEB4, GraphemeBreak::lv),
    (0xBEB5, 0xBECF, GraphemeBreak::lvt),
    (0xBED0, 0xBED0, GraphemeBreak::lv),
    (0xBED1, 0xBEEB, GraphemeBreak::lvt),
    (0xBEEC, 0xBEEC, GraphemeBreak::lv),
    (0xBEED, 0xBF07, GraphemeBreak::lvt),
    (0xBF08, 0xBF08, GraphemeBreak::lv),
    (0xBF09, 0xBF23, GraphemeBreak::lvt),
    (0xBF24, 0xBF24, GraphemeBreak::lv),
    (0xBF25, 0xBF3F, GraphemeBreak::lvt),
    (0xBF40, 0xBF40, GraphemeBreak::lv),
    (0xBF41, 0xBF5B, GraphemeBreak::lvt),
    (0xBF5C, 0xBF5C, GraphemeBreak::lv),
    (0xBF5D, 0xBF77, GraphemeBreak::lvt),
    (0xBF78, 0xBF78, GraphemeBreak::lv),
    (0xBF79, 0xBF93, GraphemeBreak::lvt),
    (0xBF94, 0xBF94, GraphemeBreak::lv),
    (0xBF95, 0xBFAF, GraphemeBreak::lvt),
    (0xBFB0, 0xBFB0, GraphemeBreak::lv),
    (0xBFB1, 0xBFCB, GraphemeBreak::lvt),
    (0xBFCC, 0xBFCC, GraphemeBreak::lv),
    (0xBFCD, 0xBFE7, GraphemeBreak::lvt),
    (0xBFE8, 0xBFE8, GraphemeBreak::lv),
    (0xBFE9, 0xC003, GraphemeBreak::lvt),
    (0xC004, 0xC004, GraphemeBreak::lv),
    (0xC005, 0xC01F, GraphemeBreak::lvt),
    (0xC020, 0xC020, GraphemeBreak::lv),
    (0xC021, 0xC03B, GraphemeBreak::lvt),
    (0xC03C, 0xC03C, GraphemeBreak::lv),
    (0xC03D, 0xC057, GraphemeBreak::lvt),
    (0xC058, 0xC058, GraphemeBreak::lv),
    (0xC059, 0xC073, GraphemeBreak::lvt),
    (0xC074, 0xC074, GraphemeBreak::lv),
    (0xC075, 0xC08F, GraphemeBreak::lvt),
    (0xC090, 0xC090, GraphemeBreak::lv),
    (0xC091, 0xC0AB, GraphemeBreak::lvt),
    (0xC0AC, 0xC0AC, GraphemeBreak::lv),
    (0xC0AD, 0xC0C7, GraphemeBreak::lvt),
    (0xC0C8, 0xC0C8, GraphemeBreak::lv),
    (0xC0C9, 0xC0E3, GraphemeBreak::lvt),
    (0xC0E4, 0xC0E4, GraphemeBreak::lv),
    (0xC0E5, 0xC0FF, GraphemeBreak::lvt),
    (0xC100, 0xC100, GraphemeBreak::lv),
    (0xC101, 0xC11B, GraphemeBreak::lvt),
    (0xC11C, 0xC11C, GraphemeBreak::lv),
    (0xC11D, 0xC137, GraphemeBreak::lvt),
    (0xC138, 0xC138, GraphemeBreak::lv),
    (0xC139, 0xC153, GraphemeBreak::lvt),
    (0xC154, 0xC154, GraphemeBreak::lv),
    (0xC155, 0xC16F, GraphemeBreak::lvt),
    (0xC170, 0xC170, GraphemeBreak::lv),
    (0xC171, 0xC18B, GraphemeBreak::lvt),
    (0xC18C, 0xC18C, GraphemeBreak::lv),
    (0xC18D, 0xC1A7, GraphemeBreak::lvt),
    (0xC1A8, 0xC1A8, GraphemeBreak::lv),
    (0xC1A9, 0xC1C3, GraphemeBreak::lvt),
    (0xC1C4, 0xC1C4, GraphemeBreak::lv),
    (0xC1C5, 0xC1DF, GraphemeBreak::lvt),
    (0xC1E0, 0xC1E0, GraphemeBreak::lv),
    (0xC1E1, 0xC1FB, GraphemeBreak::lvt),
    (0xC1FC, 0xC1FC, GraphemeBreak::lv),
    (0xC1FD, 0xC217, GraphemeBreak::lvt),
    (0xC218, 0xC218, GraphemeBreak::lv),
    (0xC219, 0xC233, GraphemeBreak::lvt),
    (0xC234, 0xC234, GraphemeBreak::lv),
    (0xC235, 0xC24F, GraphemeBreak::lvt),
    (0xC250, 0xC250, GraphemeBreak::lv),
    (0xC251, 0xC26B, GraphemeBreak::lvt),
    (0xC26C, 0xC26C, GraphemeBreak::lv),
    (0xC26D, 0xC287, GraphemeBreak::lvt),
    (0xC288, 0xC288, GraphemeBreak::lv),
    (0xC289, 0xC2A3, GraphemeBreak::lvt),
    (0xC2A4, 0xC2A4, GraphemeBreak::lv),
    (0xC2A5, 0xC2BF, GraphemeBreak::lvt),
    (0xC2C0, 0xC2C0, GraphemeBreak::lv),
    (0xC2C1, 0xC2DB, GraphemeBreak::lvt),
    (0xC2DC, 0xC2DC, GraphemeBreak::lv),
    (0xC2DD, 0xC2F7, GraphemeBreak::lvt),
    (0xC2F8, 0xC2F8, GraphemeBreak::lv),
    (0xC2F9, 0xC313, GraphemeBreak::lvt),
    (0xC314, 0xC314, GraphemeBreak::lv),
    (0xC315, 0xC32F, GraphemeBreak::lvt),
    (0xC330, 0xC330, GraphemeBreak::lv),
    (0xC331, 0xC34B, GraphemeBreak::lvt),
    (0xC34C, 0xC34C, GraphemeBreak::lv),
    (0xC34D, 0xC367, GraphemeBreak::lvt),
    (0xC368, 0xC368, GraphemeBreak::lv),
    (0xC369, 0xC383, GraphemeBreak::lvt),
    (0xC384, 0xC384, GraphemeBreak::lv),
    (0xC385, 0xC39F, GraphemeBreak::lvt),
    (0xC3A0, 0xC3A0, GraphemeBreak::lv),
    (0xC3A1, 0xC3BB, GraphemeBreak::lvt),
    (0xC3BC, 0xC3BC, GraphemeBreak::lv),
    (0xC3BD, 0xC3D7, GraphemeBreak::lvt),
    (0xC3D8, 0xC3D8, GraphemeBreak::lv),
    (0xC3D9, 0xC3F3, GraphemeBreak::lvt),
    (0xC3F4, 0xC3F4, GraphemeBreak::lv),
    (0xC3F5, 0xC40F, GraphemeBreak::lvt),
    (0xC410, 0xC410, GraphemeBreak::lv),
    (0xC411, 0xC42B, GraphemeBreak::lvt),
    (0xC42C, 0xC42C, GraphemeBreak::lv),
    (0xC42D, 0xC447, GraphemeBreak::lvt),
    (0xC448, 0xC448, GraphemeBreak::lv),
    (0xC449, 0xC463, GraphemeBreak::lvt),
    (0xC464, 0xC464, GraphemeBreak::lv),
    (0xC465, 0xC47F, GraphemeBreak::lvt),
    (0xC480, 0xC480, GraphemeBreak::lv),
    (0xC481, 0xC49B, GraphemeBreak::lvt),
    (0xC49C, 0xC49C, GraphemeBreak::lv),
    (0xC49D, 0xC4B7, GraphemeBreak::lvt),
    (0xC4B8, 0xC4B8, GraphemeBreak::lv),
    (0xC4B9, 0xC4D3, GraphemeBreak::lvt),
    (0xC4D4, 0xC4D4, GraphemeBreak::lv),
    (0xC4D5, 0xC4EF, GraphemeBreak::lvt),
    (0xC4F0, 0xC4F0, GraphemeBreak::lv),
    (0xC4F1, 0xC50B, GraphemeBreak::lvt),
    (0xC50C, 0xC50C, GraphemeBreak::lv),
    (0xC50D, 0xC527, GraphemeBreak::lvt),
    (0xC528, 0xC528, GraphemeBreak::lv),
    (0xC529, 0xC543, GraphemeBreak::lvt),
    (0xC544, 0xC544, GraphemeBreak::lv),
    (0xC545, 0xC55F, GraphemeBreak::lvt),
    (0xC560, 0xC560, GraphemeBreak::lv),
    (0xC561, 0xC57B, GraphemeBreak::lvt),
    (0xC57C, 0xC57C, GraphemeBreak::lv),
    (0xC57D, 0xC597, GraphemeBreak::lvt),
    (0xC598, 0xC598, GraphemeBreak::lv),
    (0xC599, 0xC5B3, GraphemeBreak::lvt),
    (0xC5B4, 0xC5B4, GraphemeBreak::lv),
    (0xC5B5, 0xC5CF, GraphemeBreak::lvt),
    (0xC5D0, 0xC5D0, GraphemeBreak::lv),
    (0xC5D1, 0xC5EB, GraphemeBreak::lvt),
    (0xC5EC, 0xC5EC, GraphemeBreak::lv),
    (0xC5ED, 0xC607, GraphemeBreak::lvt),
    (0xC608, 0xC608, GraphemeBreak::lv),
    (0xC609, 0xC623, GraphemeBreak::lvt),
    (0xC624, 0xC624, GraphemeBreak::lv),
    (0xC625, 0xC63F, GraphemeBreak::lvt),
    (0xC640, 0xC640, GraphemeBreak::lv),
    (0xC641, 0xC65B, GraphemeBreak::lvt),
    (0xC65C, 0xC65C, GraphemeBreak::lv),
    (0xC65D, 0xC677, GraphemeBreak::lvt),
    (0xC678, 0xC678, GraphemeBreak::lv),
    (0xC679, 0xC693, GraphemeBreak::lvt),
    (0xC694, 0xC694, GraphemeBreak::lv),
    (0xC695, 0xC6AF, GraphemeBreak::lvt),
    (0xC6B0, 0xC6B0, GraphemeBreak::lv),
    (0xC6B1, 0xC6CB, GraphemeBreak::lvt),
    (0xC6CC, 0xC6CC, GraphemeBreak::lv),
    (0xC6CD, 0xC6E7, GraphemeBreak::lvt),
    (0xC6E8, 0xC6E8, GraphemeBreak::lv),
    (0xC6E9, 0xC703, GraphemeBreak::lvt),
    (0xC704, 0xC704, GraphemeBreak::lv),
    (0xC705, 0xC71F, GraphemeBreak::lvt),
    (0xC720, 0xC720, GraphemeBreak::lv),
    (0xC721, 0xC73B, GraphemeBreak::lvt),
    (0xC73C, 0xC73C, GraphemeBreak::lv),
    (0xC73D, 0xC757, GraphemeBreak::lvt),
    (0xC758, 0xC758, GraphemeBreak::lv),
    (0xC759, 0xC773, GraphemeBreak::lvt),
    (0xC774, 0xC774, GraphemeBreak::lv),
    (0xC775, 0xC78F, GraphemeBreak::lvt),
    (0xC790, 0xC790, GraphemeBreak::lv),
    (0xC791, 0xC7AB, GraphemeBreak::lvt),
    (0xC7AC, 0xC7AC, GraphemeBreak::lv),
    (0xC7AD, 0xC7C7, GraphemeBreak::lvt),
    (0xC7C8, 0xC7C8, GraphemeBreak::lv),
    (0xC7C9, 0xC7E3, GraphemeBreak::lvt),
    (0xC7E4, 0xC7E4, GraphemeBreak::lv),
    (0xC7E5, 0xC7FF, GraphemeBreak::lvt),
    (0xC800, 0xC800, GraphemeBreak::lv),
    (0xC801, 0xC81B, GraphemeBreak::lvt),
    (0xC81C, 0xC81C, GraphemeBreak::lv),
    (0xC81D, 0xC837, GraphemeBreak::lvt),
    (0xC838, 0xC838, GraphemeBreak::lv),
    (0xC839, 0xC853, GraphemeBreak::lvt),
    (0xC854, 0xC854, GraphemeBreak::lv),
    (0xC855, 0xC86F, GraphemeBreak::lvt),
    (0xC870, 0xC870, GraphemeBreak::lv),
    (0xC871, 0xC88B, GraphemeBreak::lvt),
    (0xC88C, 0xC88C, GraphemeBreak::lv),
    (0xC88D, 0xC8A7, GraphemeBreak::lvt),
    (0xC8A8, 0xC8A8, GraphemeBreak::lv),
    (0xC8A9, 0xC8C3, GraphemeBreak::lvt),
    (0xC8C4, 0xC8C4, GraphemeBreak::lv),
    (0xC8C5, 0xC8DF, GraphemeBreak::lvt),
    (0xC8E0, 0xC8E0, GraphemeBreak::lv),
    (0xC8E1, 0xC8FB, GraphemeBreak::lvt),
    (0xC8FC, 0xC8FC, GraphemeBreak::lv),
    (0xC8FD, 0xC917, GraphemeBreak::lvt),
    (0xC918, 0xC918, GraphemeBreak::lv),
    (0xC919, 0xC933, GraphemeBreak::lvt),
    (0xC934, 0xC934, GraphemeBreak::lv),
    (0xC935, 0xC94F, GraphemeBreak::lvt),
    (0xC950, 0xC950, GraphemeBreak::lv),
    (0xC951, 0xC96B, GraphemeBreak::lvt),
    (0xC96C, 0xC96C, GraphemeBreak::lv),
    (0xC96D, 0xC987, GraphemeBreak::lvt),
    (0xC988, 0xC988, GraphemeBreak::lv),
    (0xC989, 0xC9A3, GraphemeBreak::lvt),
    (0xC9A4, 0xC9A4, GraphemeBreak::lv),
    (0xC9A5, 0xC9BF, GraphemeBreak::lvt),
    (0xC9C0, 0xC9C0, GraphemeBreak::lv),
    (0xC9C1, 0xC9DB, GraphemeBreak::lvt),
    (0xC9DC, 0xC9DC, GraphemeBreak::lv),
    (0xC9DD, 0xC9F7, GraphemeBreak::lvt),
    (0xC9F8, 0xC9F8, GraphemeBreak::lv),
    (0xC9F9, 0xCA13, GraphemeBreak::lvt),
    (0xCA14, 0xCA14, GraphemeBreak::lv),
    (0xCA15, 0xCA2F, GraphemeBreak::lvt),
    (0xCA30, 0xCA30, GraphemeBreak::lv),
    (0xCA31, 0xCA4B, GraphemeBreak::lvt),
    (0xCA4C, 0xCA4C, GraphemeBreak::lv),
    (0xCA4D, 0xCA67, GraphemeBreak::lvt),
    (0xCA68, 0xCA68, GraphemeBreak::lv),
    (0xCA69, 0xCA83, GraphemeBreak::lvt),
    (0xCA84, 0xCA84, GraphemeBreak::lv),
    (0xCA85, 0xCA9F, GraphemeBreak::lvt),
    (0xCAA0, 0xCAA0, GraphemeBreak::lv),
    (0xCAA1, 0xCABB, GraphemeBreak::lvt),
    (0xCABC, 0xCABC, GraphemeBreak::lv),
    (0xCABD, 0xCAD7, GraphemeBreak::lvt),
    (0xCAD8, 0xCAD8, GraphemeBreak::lv),
    (0xCAD9, 0xCAF3, GraphemeBreak::lvt),
    (0xCAF4, 0xCAF4, GraphemeBreak::lv),
    (0xCAF5, 0xCB0F, GraphemeBreak::lvt),
    (0xCB10, 0xCB10, GraphemeBreak::lv),
    (0xCB11, 0xCB2B, GraphemeBreak::lvt),
    (0xCB2C, 0xCB2C, GraphemeBreak::lv),
    (0xCB2D, 0xCB47, GraphemeBreak::lvt),
    (0xCB48, 0xCB48, GraphemeBreak::lv),
    (0xCB49, 0xCB63, GraphemeBreak::lvt),
    (0xCB64, 0xCB64, GraphemeBreak::lv),
    (0xCB65, 0xCB7F, GraphemeBreak::lvt),
    (0xCB80, 0xCB80, GraphemeBreak::lv),
    (0xCB81, 0xCB9B, GraphemeBreak::lvt),
    (0xCB9C, 0xCB9C, GraphemeBreak::lv),
    (0xCB9D, 0xCBB7, GraphemeBreak::lvt),
    (0xCBB8, 0xCBB8, GraphemeBreak::lv),
    (0xCBB9, 0xCBD3, GraphemeBreak::lvt),
    (0xCBD4, 0xCBD4, GraphemeBreak::lv),
    (0xCBD5, 0xCBEF, GraphemeBreak::lvt),
    (0xCBF0, 0xCBF0, GraphemeBreak::lv),
    (0xCBF1, 0xCC0B, GraphemeBreak::lvt),
    (0xCC0C, 0xCC0C, GraphemeBreak::lv),
    (0xCC0D, 0xCC27, GraphemeBreak::lvt),
    (0xCC28, 0xCC28, GraphemeBreak::lv),
    (0xCC29, 0xCC43, GraphemeBreak::lvt),
    (0xCC44, 0xCC44, GraphemeBreak::lv),
    (0xCC45, 0xCC5F, GraphemeBreak::lvt),
    (0xCC60, 0xCC60, GraphemeBreak::lv),
    (0xCC61, 0xCC7B, GraphemeBreak::lvt),
    (0xCC7C, 0xCC7C, GraphemeBreak::lv),
    (0xCC7D, 0xCC97, GraphemeBreak::lvt),
    (0xCC98, 0xCC98, GraphemeBreak::lv),
    (0xCC99, 0xCCB3, GraphemeBreak::lvt),
    (0xCCB4, 0xCCB4, GraphemeBreak::lv),
    (0xCCB5, 0xCCCF, GraphemeBreak::lvt),
    (0xCCD0, 0xCCD0, GraphemeBreak::lv),
    (0xCCD1, 0xCCEB, GraphemeBreak::lvt),
    (0xCCEC, 0xCCEC, GraphemeBreak::lv),
    (0xCCED, 0xCD07, GraphemeBreak::lvt),
    (0xCD08, 0xCD08, GraphemeBreak::lv),
    (0xCD09, 0xCD23, GraphemeBreak::lvt),
    (0xCD24, 0xCD24, GraphemeBreak::lv),
    (0xCD25, 0xCD3F, GraphemeBreak::lvt),
    (0xCD40, 0xCD40, GraphemeBreak::lv),
    (0xCD41, 0xCD5B, GraphemeBreak::lvt),
    (0xCD5C, 0xCD5C, GraphemeBreak::lv),
    (0xCD5D, 0xCD77, GraphemeBreak::lvt),
    (0xCD78, 0xCD78, GraphemeBreak::lv),
    (0xCD79, 0xCD93, GraphemeBreak::lvt),
    (0xCD94, 0xCD94, GraphemeBreak::lv),
    (0xCD95, 0xCDAF, GraphemeBreak::lvt),
    (0xCDB0, 0xCDB0, GraphemeBreak::lv),
    (0xCDB1, 0xCDCB, GraphemeBreak::lvt),
    (0xCDCC, 0xCDCC, GraphemeBreak::lv),
    (0xCDCD, 0xCDE7, GraphemeBreak::lvt),
    (0xCDE8, 0xCDE8, GraphemeBreak::lv),
    (0xCDE9, 0xCE03, GraphemeBreak::lvt),
    (0xCE04, 0xCE04, GraphemeBreak::lv),
    (0xCE05, 0xCE1F, GraphemeBreak::lvt),
    (0xCE20, 0xCE20, GraphemeBreak::lv),
    (0xCE21, 0xCE3B, GraphemeBreak::lvt),
    (0xCE3C, 0xCE3C, GraphemeBreak::lv),
    (0xCE3D, 0xCE57, GraphemeBreak::lvt),
    (0xCE58, 0xCE58, GraphemeBreak::lv),
    (0xCE59, 0xCE73, GraphemeBreak::lvt),
    (0xCE74, 0xCE74, GraphemeBreak::lv),
    (0xCE75, 0xCE8F, GraphemeBreak::lvt),
    (0xCE90, 0xCE90, GraphemeBreak::lv),
    (0xCE91, 0xCEAB, GraphemeBreak::lvt),
    (0xCEAC, 0xCEAC, GraphemeBreak::lv),
    (0xCEAD, 0xCEC7, GraphemeBreak::lvt),
    (0xCEC8, 0xCEC8, GraphemeBreak::lv),
    (0xCEC9, 0xCEE3, GraphemeBreak::lvt),
    (0xCEE4, 0xCEE4, GraphemeBreak::lv),
    (0xCEE5, 0xCEFF, GraphemeBreak::lvt),
    (0xCF00, 0xCF00, GraphemeBreak::lv),
    (0xCF01, 0xCF1B, GraphemeBreak::lvt),
    (0xCF1C, 0xCF1C, GraphemeBreak::lv),
    (0xCF1D, 0xCF37, GraphemeBreak::lvt),
    (0xCF38, 0xCF38, GraphemeBreak::lv),
    (0xCF39, 0xCF53, GraphemeBreak::lvt),
    (0xCF54, 0xCF54, GraphemeBreak::lv),
    (0xCF55, 0xCF6F, GraphemeBreak::lvt),
    (0xCF70, 0xCF70, GraphemeBreak::lv),
    (0xCF71, 0xCF8B, GraphemeBreak::lvt),
    (0xCF8C, 0xCF8C, GraphemeBreak::lv),
    (0xCF8D, 0xCFA7, GraphemeBreak::lvt),
    (0xCFA8, 0xCFA8, GraphemeBreak::lv),
    (0xCFA9, 0xCFC3, GraphemeBreak::lvt),
    (0xCFC4, 0xCFC4, GraphemeBreak::lv),
    (0xCFC5, 0xCFDF, GraphemeBreak::lvt),
    (0xCFE0, 0xCFE0, GraphemeBreak::lv),
    (0xCFE1, 0xCFFB, GraphemeBreak::lvt),
    (0xCFFC, 0xCFFC, GraphemeBreak::lv),
    (0xCFFD, 0xD017, GraphemeBreak::lvt),
    (0xD018, 0xD018, GraphemeBreak::lv),
    (0xD019, 0xD033, GraphemeBreak::lvt),
    (0xD034, 0xD034, GraphemeBreak::lv),
    (0xD035, 0xD04F, GraphemeBreak::lvt),
    (0xD050, 0xD050, GraphemeBreak::lv),
    (0xD051, 0xD06B, GraphemeBreak::lvt),
    (0xD06C, 0xD06C, GraphemeBreak::lv),
    (0xD06D, 0xD087, GraphemeBreak::lvt),
    (0xD088, 0xD088, GraphemeBreak::lv),
    (0xD089, 0xD0A3, GraphemeBreak::lvt),
    (0xD0A4, 0xD0A4, GraphemeBreak::lv),
    (0xD0A5, 0xD0BF, GraphemeBreak::lvt),
    (0xD0C0, 0xD0C0, GraphemeBreak::lv),
    (0xD0C1, 0xD0DB, GraphemeBreak::lvt),
    (0xD0DC, 0xD0DC, GraphemeBreak::lv),
    (0xD0DD, 0xD0F7, GraphemeBreak::lvt),
    (0xD0F8, 0xD0F8, GraphemeBreak::lv),
    (0xD0F9, 0xD113, GraphemeBreak::lvt),
    (0xD114, 0xD114, GraphemeBreak::lv),
    (0xD115, 0xD12F, GraphemeBreak::lvt),
    (0xD130, 0xD130, GraphemeBreak::lv),
    (0xD131, 0xD14B, GraphemeBreak::lvt),
    (0xD14C, 0xD14C, GraphemeBreak::lv),
    (0xD14D, 0xD167, GraphemeBreak::lvt),
    (0xD168, 0xD168, GraphemeBreak::lv),
    (0xD169, 0xD183, GraphemeBreak::lvt),
    (0xD184, 0xD184, GraphemeBreak::lv),
    (0xD185, 0xD19F, GraphemeBreak::lvt),
    (0xD1A0, 0xD1A0, GraphemeBreak::lv),
    (0xD1A1, 0xD1BB, GraphemeBreak::lvt),
    (0xD1BC, 0xD1BC, GraphemeBreak::lv),
    (0xD1BD, 0xD1D7, GraphemeBreak::lvt),
    (0xD1D8, 0xD1D8, GraphemeBreak::lv),
    (0xD1D9, 0xD1F3, GraphemeBreak::lvt),
    (0xD1F4, 0xD1F4, GraphemeBreak::lv),
    (0xD1F5, 0xD20F, GraphemeBreak::lvt),
    (0xD210, 0xD210, GraphemeBreak::lv),
    (0xD211, 0xD22B, GraphemeBreak::lvt),
    (0xD22C, 0xD22C, GraphemeBreak::lv),
    (0xD22D, 0xD247, GraphemeBreak::lvt),
    (0xD248, 0xD248, GraphemeBreak::lv),
    (0xD249, 0xD263, GraphemeBreak::lvt),
    (0xD264, 0xD264, GraphemeBreak::lv),
    (0xD265, 0xD27F, GraphemeBreak::lvt),
    (0xD280, 0xD280, GraphemeBreak::lv),
    (0xD281, 0xD29B, GraphemeBreak::lvt),
    (0xD29C, 0xD29C, GraphemeBreak::lv),
    (0xD29D, 0xD2B7, GraphemeBreak::lvt),
    (0xD2B8, 0xD2B8, GraphemeBreak::lv),
    (0xD2B9, 0xD2D3, GraphemeBreak::lvt),
    (0xD2D4, 0xD2D4, GraphemeBreak::lv),
    (0xD2D5, 0xD2EF, GraphemeBreak::lvt),
    (0xD2F0, 0xD2F0, GraphemeBreak::lv),
    (0xD2F1, 0xD30B, GraphemeBreak::lvt),
    (0xD30C, 0xD30C, GraphemeBreak::lv),
    (0xD30D, 0xD327, GraphemeBreak::lvt),
    (0xD328, 0xD328, GraphemeBreak::lv),
    (0xD329, 0xD343, GraphemeBreak::lvt),
    (0xD344, 0xD344, GraphemeBreak::lv),
    (0xD345, 0xD35F, GraphemeBreak::lvt),
    (0xD360, 0xD360, GraphemeBreak::lv),
    (0xD361, 0xD37B, GraphemeBreak::lvt),
    (0xD37C, 0xD37C, GraphemeBreak::lv),
    (0xD37D, 0xD397, GraphemeBreak::lvt),
    (0xD398, 0xD398, GraphemeBreak::lv),
    (0xD399, 0xD3B3, GraphemeBreak::lvt),
    (0xD3B4, 0xD3B4, GraphemeBreak::lv),
    (0xD3B5, 0xD3CF, GraphemeBreak::lvt),
    (0xD3D0, 0xD3D0, GraphemeBreak::lv),
    (0xD3D1, 0xD3EB, GraphemeBreak::lvt),
    (0xD3EC, 0xD3EC, GraphemeBreak::lv),
    (0xD3ED, 0xD407, GraphemeBreak::lvt),
    (0xD408, 0xD408, GraphemeBreak::lv),
    (0xD409, 0xD423, GraphemeBreak::lvt),
    (0xD424, 0xD424, GraphemeBreak::lv),
    (0xD425, 0xD43F, GraphemeBreak::lvt),
    (0xD440, 0xD440, GraphemeBreak::lv),
    (0xD441, 0xD45B, GraphemeBreak::lvt),
    (0xD45C, 0xD45C, GraphemeBreak::lv),
    (0xD45D, 0xD477, GraphemeBreak::lvt),
    (0xD478, 0xD478, GraphemeBreak::lv),
    (0xD479, 0xD493, GraphemeBreak::lvt),
    (0xD494, 0xD494, GraphemeBreak::lv),
    (0xD495, 0xD4AF, GraphemeBreak::lvt),
    (0xD4B0, 0xD4B0, GraphemeBreak::lv),
    (0xD4B1, 0xD4CB, GraphemeBreak::lvt),
    (0xD4CC, 0xD4CC, GraphemeBreak::lv),
    (0xD4CD, 0xD4E7, GraphemeBreak::lvt),
    (0xD4E8, 0xD4E8, GraphemeBreak::lv),
    (0xD4E9, 0xD503, GraphemeBreak::lvt),
    (0xD504, 0xD504, GraphemeBreak::lv),
    (0xD505, 0xD51F, GraphemeBreak::lvt),
    (0xD520, 0xD520, GraphemeBreak::lv),
    (0xD521, 0xD53B, GraphemeBreak::lvt),
    (0xD53C, 0xD53C, GraphemeBreak::lv),
    (0xD53D, 0xD557, GraphemeBreak::lvt),
    (0xD558, 0xD558, GraphemeBreak::lv),
    (0xD559, 0xD573, GraphemeBreak::lvt),
    (0xD574, 0xD574, GraphemeBreak::lv),
    (0xD575, 0xD58F, GraphemeBreak::lvt),
    (0xD590, 0xD590, GraphemeBreak::lv),
    (0xD591, 0xD5AB, GraphemeBreak::lvt),
    (0xD5AC, 0xD5AC, GraphemeBreak::lv),
    (0xD5AD, 0xD5C7, GraphemeBreak::lvt),
    (0xD5C8, 0xD5C8, GraphemeBreak::lv),
    (0xD5C9, 0xD5E3, GraphemeBreak::lvt),
    (0xD5E4, 0xD5E4, GraphemeBreak::lv),
    (0xD5E5, 0xD5FF, GraphemeBreak::lvt),
    (0xD600, 0xD600, GraphemeBreak::lv),
    (0xD601, 0xD61B, GraphemeBreak::lvt),
    (0xD61C, 0xD61C, GraphemeBreak::lv),
    (0xD61D, 0xD637, GraphemeBreak::lvt),
    (0xD638, 0xD638, GraphemeBreak::lv),
    (0xD639, 0xD653, GraphemeBreak::lvt),
    (0xD654, 0xD654, GraphemeBreak::lv),
    (0xD655, 0xD66F, GraphemeBreak::lvt),
    (0xD670, 0xD670, GraphemeBreak::lv),
    (0xD671, 0xD68B, GraphemeBreak::lvt),
    (0xD68C, 0xD68C, GraphemeBreak::lv),
    (0xD68D, 0xD6A7, GraphemeBreak::lvt),
    (0xD6A8, 0xD6A8, GraphemeBreak::lv),
    (0xD6A9, 0xD6C3, GraphemeBreak::lvt),
    (0xD6C4, 0xD6C4, GraphemeBreak::lv),
    (0xD6C5, 0xD6DF, GraphemeBreak::lvt),
    (0xD6E0, 0xD6E0, GraphemeBreak::lv),
    (0xD6E1, 0xD6FB, GraphemeBreak::lvt),
    (0xD6FC, 0xD6FC, GraphemeBreak::lv),
    (0xD6FD, 0xD717, GraphemeBreak::lvt),
    (0xD718, 0xD718, GraphemeBreak::lv),
    (0xD719, 0xD733, GraphemeBreak::lvt),
    (0xD734, 0xD734, GraphemeBreak::lv),
    (0xD735, 0xD74F, GraphemeBreak::lvt),
    (0xD750, 0xD750, GraphemeBreak::lv),
    (0xD751, 0xD76B, GraphemeBreak::lvt),
    (0xD76C, 0xD76C, GraphemeBreak::lv),
    (0xD76D, 0xD787, GraphemeBreak::lvt),
    (0xD788, 0xD788, GraphemeBreak::lv),
    (0xD789, 0xD7A3, GraphemeBreak::lvt),
    (0xD7B0, 0xD7C6, GraphemeBreak::v),
    (0xD7CB, 0xD7FB, GraphemeBreak::t),
    (0xFB1E, 0xFB1E, GraphemeBreak::indic_conjunct_break_extend),
    (0xFE00, 0xFE0F, GraphemeBreak::indic_conjunct_break_extend),
    (0xFE20, 0xFE2F, GraphemeBreak::indic_conjunct_break_extend),
    (0xFEFF, 0xFEFF, GraphemeBreak::control),
    (0xFF9E, 0xFF9F, GraphemeBreak::indic_conjunct_break_extend),
    (0xFFF0, 0xFFFB, GraphemeBreak::control),
    (0x101FD, 0x101FD, GraphemeBreak::indic_conjunct_break_extend),
    (0x102E0, 0x102E0, GraphemeBreak::indic_conjunct_break_extend),
    (0x10376, 0x1037A, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x10A00,
        0x10A00,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x10A01, 0x10A03, GraphemeBreak::indic_conjunct_break_extend),
    (0x10A05, 0x10A06, GraphemeBreak::indic_conjunct_break_extend),
    (0x10A0C, 0x10A0F, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x10A10,
        0x10A13,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x10A15,
        0x10A17,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x10A19,
        0x10A35,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x10A38, 0x10A3A, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x10A3F,
        0x10A3F,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x10AE5, 0x10AE6, GraphemeBreak::indic_conjunct_break_extend),
    (0x10D24, 0x10D27, GraphemeBreak::indic_conjunct_break_extend),
    (0x10D69, 0x10D6D, GraphemeBreak::indic_conjunct_break_extend),
    (0x10EAB, 0x10EAC, GraphemeBreak::indic_conjunct_break_extend),
    (0x10ECB, 0x10ECF, GraphemeBreak::indic_conjunct_break_extend),
    (0x10EF0, 0x10EFF, GraphemeBreak::indic_conjunct_break_extend),
    (0x10F46, 0x10F50, GraphemeBreak::indic_conjunct_break_extend),
    (0x10F82, 0x10F85, GraphemeBreak::indic_conjunct_break_extend),
    (0x11000, 0x11000, GraphemeBreak::spacing_mark),
    (0x11001, 0x11001, GraphemeBreak::indic_conjunct_break_extend),
    (0x11002, 0x11002, GraphemeBreak::spacing_mark),
    (0x11038, 0x11046, GraphemeBreak::indic_conjunct_break_extend),
    (0x11070, 0x11070, GraphemeBreak::indic_conjunct_break_extend),
    (0x11073, 0x11074, GraphemeBreak::indic_conjunct_break_extend),
    (0x1107F, 0x11081, GraphemeBreak::indic_conjunct_break_extend),
    (0x11082, 0x11082, GraphemeBreak::spacing_mark),
    (0x110B0, 0x110B2, GraphemeBreak::spacing_mark),
    (0x110B3, 0x110B6, GraphemeBreak::indic_conjunct_break_extend),
    (0x110B7, 0x110B8, GraphemeBreak::spacing_mark),
    (0x110B9, 0x110BA, GraphemeBreak::indic_conjunct_break_extend),
    (0x110BD, 0x110BD, GraphemeBreak::prepend),
    (0x110C2, 0x110C2, GraphemeBreak::indic_conjunct_break_extend),
    (0x110CD, 0x110CD, GraphemeBreak::prepend),
    (0x11100, 0x11102, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11103,
        0x11126,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11127, 0x1112B, GraphemeBreak::indic_conjunct_break_extend),
    (0x1112C, 0x1112C, GraphemeBreak::spacing_mark),
    (0x1112D, 0x11132, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11133,
        0x11133,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x11134, 0x11134, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11144,
        0x11144,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11145, 0x11146, GraphemeBreak::spacing_mark),
    (
        0x11147,
        0x11147,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11173, 0x11173, GraphemeBreak::indic_conjunct_break_extend),
    (0x11180, 0x11181, GraphemeBreak::indic_conjunct_break_extend),
    (0x11182, 0x11182, GraphemeBreak::spacing_mark),
    (0x111B3, 0x111B5, GraphemeBreak::spacing_mark),
    (0x111B6, 0x111BE, GraphemeBreak::indic_conjunct_break_extend),
    (0x111BF, 0x111BF, GraphemeBreak::spacing_mark),
    (0x111C0, 0x111C0, GraphemeBreak::indic_conjunct_break_extend),
    (0x111C2, 0x111C3, GraphemeBreak::prepend),
    (0x111C9, 0x111CC, GraphemeBreak::indic_conjunct_break_extend),
    (0x111CE, 0x111CE, GraphemeBreak::spacing_mark),
    (0x111CF, 0x111CF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1122C, 0x1122E, GraphemeBreak::spacing_mark),
    (0x1122F, 0x11231, GraphemeBreak::indic_conjunct_break_extend),
    (0x11232, 0x11233, GraphemeBreak::spacing_mark),
    (0x11234, 0x11237, GraphemeBreak::indic_conjunct_break_extend),
    (0x1123E, 0x1123E, GraphemeBreak::indic_conjunct_break_extend),
    (0x11241, 0x11241, GraphemeBreak::indic_conjunct_break_extend),
    (0x112DF, 0x112DF, GraphemeBreak::indic_conjunct_break_extend),
    (0x112E0, 0x112E2, GraphemeBreak::spacing_mark),
    (0x112E3, 0x112EA, GraphemeBreak::indic_conjunct_break_extend),
    (0x11300, 0x11301, GraphemeBreak::indic_conjunct_break_extend),
    (0x11302, 0x11303, GraphemeBreak::spacing_mark),
    (0x1133B, 0x1133C, GraphemeBreak::indic_conjunct_break_extend),
    (0x1133E, 0x1133E, GraphemeBreak::indic_conjunct_break_extend),
    (0x1133F, 0x1133F, GraphemeBreak::spacing_mark),
    (0x11340, 0x11340, GraphemeBreak::indic_conjunct_break_extend),
    (0x11341, 0x11344, GraphemeBreak::spacing_mark),
    (0x11347, 0x11348, GraphemeBreak::spacing_mark),
    (0x1134B, 0x1134C, GraphemeBreak::spacing_mark),
    (0x1134D, 0x1134D, GraphemeBreak::indic_conjunct_break_extend),
    (0x11357, 0x11357, GraphemeBreak::indic_conjunct_break_extend),
    (0x11362, 0x11363, GraphemeBreak::spacing_mark),
    (0x11366, 0x1136C, GraphemeBreak::indic_conjunct_break_extend),
    (0x11370, 0x11374, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11380,
        0x11389,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1138B,
        0x1138B,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1138E,
        0x1138E,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x11390,
        0x113B5,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x113B8, 0x113B8, GraphemeBreak::indic_conjunct_break_extend),
    (0x113B9, 0x113BA, GraphemeBreak::spacing_mark),
    (0x113BB, 0x113C0, GraphemeBreak::indic_conjunct_break_extend),
    (0x113C2, 0x113C2, GraphemeBreak::indic_conjunct_break_extend),
    (0x113C5, 0x113C5, GraphemeBreak::indic_conjunct_break_extend),
    (0x113C7, 0x113C9, GraphemeBreak::indic_conjunct_break_extend),
    (0x113CA, 0x113CA, GraphemeBreak::spacing_mark),
    (0x113CC, 0x113CD, GraphemeBreak::spacing_mark),
    (0x113CE, 0x113CF, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x113D0,
        0x113D0,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x113D1, 0x113D1, GraphemeBreak::prepend),
    (0x113D2, 0x113D2, GraphemeBreak::indic_conjunct_break_extend),
    (0x113E1, 0x113E2, GraphemeBreak::indic_conjunct_break_extend),
    (0x11435, 0x11437, GraphemeBreak::spacing_mark),
    (0x11438, 0x1143F, GraphemeBreak::indic_conjunct_break_extend),
    (0x11440, 0x11441, GraphemeBreak::spacing_mark),
    (0x11442, 0x11444, GraphemeBreak::indic_conjunct_break_extend),
    (0x11445, 0x11445, GraphemeBreak::spacing_mark),
    (0x11446, 0x11446, GraphemeBreak::indic_conjunct_break_extend),
    (0x1145E, 0x1145E, GraphemeBreak::indic_conjunct_break_extend),
    (0x114B0, 0x114B0, GraphemeBreak::indic_conjunct_break_extend),
    (0x114B1, 0x114B2, GraphemeBreak::spacing_mark),
    (0x114B3, 0x114B8, GraphemeBreak::indic_conjunct_break_extend),
    (0x114B9, 0x114B9, GraphemeBreak::spacing_mark),
    (0x114BA, 0x114BA, GraphemeBreak::indic_conjunct_break_extend),
    (0x114BB, 0x114BC, GraphemeBreak::spacing_mark),
    (0x114BD, 0x114BD, GraphemeBreak::indic_conjunct_break_extend),
    (0x114BE, 0x114BE, GraphemeBreak::spacing_mark),
    (0x114BF, 0x114C0, GraphemeBreak::indic_conjunct_break_extend),
    (0x114C1, 0x114C1, GraphemeBreak::spacing_mark),
    (0x114C2, 0x114C3, GraphemeBreak::indic_conjunct_break_extend),
    (0x115AF, 0x115AF, GraphemeBreak::indic_conjunct_break_extend),
    (0x115B0, 0x115B1, GraphemeBreak::spacing_mark),
    (0x115B2, 0x115B5, GraphemeBreak::indic_conjunct_break_extend),
    (0x115B8, 0x115BB, GraphemeBreak::spacing_mark),
    (0x115BC, 0x115BD, GraphemeBreak::indic_conjunct_break_extend),
    (0x115BE, 0x115BE, GraphemeBreak::spacing_mark),
    (0x115BF, 0x115C0, GraphemeBreak::indic_conjunct_break_extend),
    (0x115DC, 0x115DD, GraphemeBreak::indic_conjunct_break_extend),
    (0x11630, 0x11632, GraphemeBreak::spacing_mark),
    (0x11633, 0x1163A, GraphemeBreak::indic_conjunct_break_extend),
    (0x1163B, 0x1163C, GraphemeBreak::spacing_mark),
    (0x1163D, 0x1163D, GraphemeBreak::indic_conjunct_break_extend),
    (0x1163E, 0x1163E, GraphemeBreak::spacing_mark),
    (0x1163F, 0x11640, GraphemeBreak::indic_conjunct_break_extend),
    (0x116AB, 0x116AB, GraphemeBreak::indic_conjunct_break_extend),
    (0x116AC, 0x116AC, GraphemeBreak::spacing_mark),
    (0x116AD, 0x116AD, GraphemeBreak::indic_conjunct_break_extend),
    (0x116AE, 0x116AF, GraphemeBreak::spacing_mark),
    (0x116B0, 0x116B7, GraphemeBreak::indic_conjunct_break_extend),
    (0x1171D, 0x1171D, GraphemeBreak::indic_conjunct_break_extend),
    (0x1171E, 0x1171E, GraphemeBreak::spacing_mark),
    (0x1171F, 0x1171F, GraphemeBreak::indic_conjunct_break_extend),
    (0x11722, 0x11725, GraphemeBreak::indic_conjunct_break_extend),
    (0x11726, 0x11726, GraphemeBreak::spacing_mark),
    (0x11727, 0x1172B, GraphemeBreak::indic_conjunct_break_extend),
    (0x1182C, 0x1182E, GraphemeBreak::spacing_mark),
    (0x1182F, 0x11837, GraphemeBreak::indic_conjunct_break_extend),
    (0x11838, 0x11838, GraphemeBreak::spacing_mark),
    (0x11839, 0x1183A, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11900,
        0x11906,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x11909,
        0x11909,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x1190C,
        0x11913,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x11915,
        0x11916,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x11918,
        0x1192F,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11930, 0x11930, GraphemeBreak::indic_conjunct_break_extend),
    (0x11931, 0x11935, GraphemeBreak::spacing_mark),
    (0x11937, 0x11938, GraphemeBreak::spacing_mark),
    (0x1193B, 0x1193D, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x1193E,
        0x1193E,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x1193F, 0x1193F, GraphemeBreak::prepend),
    (0x11940, 0x11940, GraphemeBreak::spacing_mark),
    (0x11941, 0x11941, GraphemeBreak::prepend),
    (0x11942, 0x11942, GraphemeBreak::spacing_mark),
    (0x11943, 0x11943, GraphemeBreak::indic_conjunct_break_extend),
    (0x119D1, 0x119D3, GraphemeBreak::spacing_mark),
    (0x119D4, 0x119D7, GraphemeBreak::indic_conjunct_break_extend),
    (0x119DA, 0x119DB, GraphemeBreak::indic_conjunct_break_extend),
    (0x119DC, 0x119DF, GraphemeBreak::spacing_mark),
    (0x119E0, 0x119E0, GraphemeBreak::indic_conjunct_break_extend),
    (0x119E4, 0x119E4, GraphemeBreak::spacing_mark),
    (
        0x11A00,
        0x11A00,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11A01, 0x11A0A, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11A0B,
        0x11A32,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11A33, 0x11A38, GraphemeBreak::indic_conjunct_break_extend),
    (0x11A39, 0x11A39, GraphemeBreak::spacing_mark),
    (
        0x11A3A,
        0x11A3A,
        GraphemeBreak::indic_conjunct_break_linker_other,
    ),
    (0x11A3B, 0x11A3E, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11A47,
        0x11A47,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (
        0x11A50,
        0x11A50,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11A51, 0x11A56, GraphemeBreak::indic_conjunct_break_extend),
    (0x11A57, 0x11A58, GraphemeBreak::spacing_mark),
    (0x11A59, 0x11A5B, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11A5C,
        0x11A83,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11A84, 0x11A89, GraphemeBreak::prepend),
    (0x11A8A, 0x11A96, GraphemeBreak::indic_conjunct_break_extend),
    (0x11A97, 0x11A97, GraphemeBreak::spacing_mark),
    (0x11A98, 0x11A98, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11A99,
        0x11A99,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (
        0x11B0A,
        0x11B0A,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11B60, 0x11B60, GraphemeBreak::indic_conjunct_break_extend),
    (0x11B61, 0x11B61, GraphemeBreak::spacing_mark),
    (0x11B62, 0x11B64, GraphemeBreak::indic_conjunct_break_extend),
    (0x11B65, 0x11B65, GraphemeBreak::spacing_mark),
    (0x11B66, 0x11B66, GraphemeBreak::indic_conjunct_break_extend),
    (0x11B67, 0x11B67, GraphemeBreak::spacing_mark),
    (0x11C2F, 0x11C2F, GraphemeBreak::spacing_mark),
    (0x11C30, 0x11C36, GraphemeBreak::indic_conjunct_break_extend),
    (0x11C38, 0x11C3D, GraphemeBreak::indic_conjunct_break_extend),
    (0x11C3E, 0x11C3E, GraphemeBreak::spacing_mark),
    (0x11C3F, 0x11C3F, GraphemeBreak::indic_conjunct_break_extend),
    (0x11C92, 0x11CA7, GraphemeBreak::indic_conjunct_break_extend),
    (0x11CA9, 0x11CA9, GraphemeBreak::spacing_mark),
    (0x11CAA, 0x11CB0, GraphemeBreak::indic_conjunct_break_extend),
    (0x11CB1, 0x11CB1, GraphemeBreak::spacing_mark),
    (0x11CB2, 0x11CB3, GraphemeBreak::indic_conjunct_break_extend),
    (0x11CB4, 0x11CB4, GraphemeBreak::spacing_mark),
    (0x11CB5, 0x11CB6, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D31, 0x11D36, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D3A, 0x11D3A, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D3C, 0x11D3D, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D3F, 0x11D45, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D46, 0x11D46, GraphemeBreak::prepend),
    (0x11D47, 0x11D47, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D8A, 0x11D8E, GraphemeBreak::spacing_mark),
    (0x11D90, 0x11D91, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D93, 0x11D94, GraphemeBreak::spacing_mark),
    (0x11D95, 0x11D95, GraphemeBreak::indic_conjunct_break_extend),
    (0x11D96, 0x11D96, GraphemeBreak::spacing_mark),
    (0x11D97, 0x11D97, GraphemeBreak::indic_conjunct_break_extend),
    (0x11DF0, 0x11DF0, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11DF1,
        0x11DF1,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11EF3, 0x11EF4, GraphemeBreak::indic_conjunct_break_extend),
    (0x11EF5, 0x11EF6, GraphemeBreak::spacing_mark),
    (0x11F00, 0x11F01, GraphemeBreak::indic_conjunct_break_extend),
    (0x11F02, 0x11F02, GraphemeBreak::prepend),
    (0x11F03, 0x11F03, GraphemeBreak::spacing_mark),
    (
        0x11F04,
        0x11F10,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (
        0x11F12,
        0x11F33,
        GraphemeBreak::indic_conjunct_break_consonant,
    ),
    (0x11F34, 0x11F35, GraphemeBreak::spacing_mark),
    (0x11F36, 0x11F3A, GraphemeBreak::indic_conjunct_break_extend),
    (0x11F3E, 0x11F3F, GraphemeBreak::spacing_mark),
    (0x11F40, 0x11F41, GraphemeBreak::indic_conjunct_break_extend),
    (
        0x11F42,
        0x11F42,
        GraphemeBreak::indic_conjunct_break_linker_extend,
    ),
    (0x11F5A, 0x11F5A, GraphemeBreak::indic_conjunct_break_extend),
    (0x13430, 0x1343F, GraphemeBreak::control),
    (0x13440, 0x13440, GraphemeBreak::indic_conjunct_break_extend),
    (0x13447, 0x13455, GraphemeBreak::indic_conjunct_break_extend),
    (0x1611E, 0x16129, GraphemeBreak::indic_conjunct_break_extend),
    (0x1612A, 0x1612C, GraphemeBreak::spacing_mark),
    (0x1612D, 0x1612F, GraphemeBreak::indic_conjunct_break_extend),
    (0x16AF0, 0x16AF4, GraphemeBreak::indic_conjunct_break_extend),
    (0x16B30, 0x16B36, GraphemeBreak::indic_conjunct_break_extend),
    (0x16D63, 0x16D63, GraphemeBreak::v),
    (0x16D67, 0x16D6A, GraphemeBreak::v),
    (0x16F4F, 0x16F4F, GraphemeBreak::indic_conjunct_break_extend),
    (0x16F51, 0x16F87, GraphemeBreak::spacing_mark),
    (0x16F8F, 0x16F92, GraphemeBreak::indic_conjunct_break_extend),
    (0x16FE4, 0x16FE4, GraphemeBreak::indic_conjunct_break_extend),
    (0x16FF0, 0x16FF1, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BC9D, 0x1BC9E, GraphemeBreak::indic_conjunct_break_extend),
    (0x1BCA0, 0x1BCA3, GraphemeBreak::control),
    (0x1CF00, 0x1CF2D, GraphemeBreak::indic_conjunct_break_extend),
    (0x1CF30, 0x1CF46, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D127, 0x1D128, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D165, 0x1D169, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D16D, 0x1D172, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D173, 0x1D17A, GraphemeBreak::control),
    (0x1D17B, 0x1D182, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D185, 0x1D18B, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D1AA, 0x1D1AD, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D242, 0x1D244, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D250, 0x1D252, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D25B, 0x1D25C, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D25F, 0x1D25F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1D280, 0x1D281, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DA00, 0x1DA36, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DA3B, 0x1DA6C, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DA75, 0x1DA75, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DA84, 0x1DA84, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DA9B, 0x1DA9F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1DAA1, 0x1DAAF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E000, 0x1E006, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E008, 0x1E018, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E01B, 0x1E021, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E023, 0x1E024, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E026, 0x1E02A, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E08F, 0x1E08F, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E130, 0x1E136, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E2AE, 0x1E2AE, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E2EC, 0x1E2EF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E4EC, 0x1E4EF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E5EE, 0x1E5EF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E6E3, 0x1E6E3, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E6E6, 0x1E6E6, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E6EE, 0x1E6EF, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E6F5, 0x1E6F5, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E8D0, 0x1E8D6, GraphemeBreak::indic_conjunct_break_extend),
    (0x1E944, 0x1E94A, GraphemeBreak::indic_conjunct_break_extend),
    (0x1F004, 0x1F004, GraphemeBreak::extended_pictographic),
    (0x1F02C, 0x1F02F, GraphemeBreak::extended_pictographic),
    (0x1F094, 0x1F09F, GraphemeBreak::extended_pictographic),
    (0x1F0AF, 0x1F0B0, GraphemeBreak::extended_pictographic),
    (0x1F0C0, 0x1F0C0, GraphemeBreak::extended_pictographic),
    (0x1F0CF, 0x1F0D0, GraphemeBreak::extended_pictographic),
    (0x1F0F6, 0x1F0FF, GraphemeBreak::extended_pictographic),
    (0x1F170, 0x1F171, GraphemeBreak::extended_pictographic),
    (0x1F17E, 0x1F17F, GraphemeBreak::extended_pictographic),
    (0x1F18E, 0x1F18E, GraphemeBreak::extended_pictographic),
    (0x1F191, 0x1F19A, GraphemeBreak::extended_pictographic),
    (0x1F1AF, 0x1F1E5, GraphemeBreak::extended_pictographic),
    (0x1F1E6, 0x1F1FF, GraphemeBreak::regional_indicator),
    (0x1F201, 0x1F20F, GraphemeBreak::extended_pictographic),
    (0x1F21A, 0x1F21A, GraphemeBreak::extended_pictographic),
    (0x1F22F, 0x1F22F, GraphemeBreak::extended_pictographic),
    (0x1F232, 0x1F23A, GraphemeBreak::extended_pictographic),
    (0x1F23C, 0x1F23F, GraphemeBreak::extended_pictographic),
    (0x1F249, 0x1F25F, GraphemeBreak::extended_pictographic),
    (0x1F266, 0x1F321, GraphemeBreak::extended_pictographic),
    (0x1F324, 0x1F384, GraphemeBreak::extended_pictographic),
    (0x1F385, 0x1F385, GraphemeBreak::emoji_modifier_base),
    (0x1F386, 0x1F393, GraphemeBreak::extended_pictographic),
    (0x1F396, 0x1F397, GraphemeBreak::extended_pictographic),
    (0x1F399, 0x1F39B, GraphemeBreak::extended_pictographic),
    (0x1F39E, 0x1F3C1, GraphemeBreak::extended_pictographic),
    (0x1F3C2, 0x1F3C4, GraphemeBreak::emoji_modifier_base),
    (0x1F3C5, 0x1F3C6, GraphemeBreak::extended_pictographic),
    (0x1F3C7, 0x1F3C7, GraphemeBreak::emoji_modifier_base),
    (0x1F3C8, 0x1F3C9, GraphemeBreak::extended_pictographic),
    (0x1F3CA, 0x1F3CC, GraphemeBreak::emoji_modifier_base),
    (0x1F3CD, 0x1F3F0, GraphemeBreak::extended_pictographic),
    (0x1F3F3, 0x1F3F5, GraphemeBreak::extended_pictographic),
    (0x1F3F7, 0x1F3FA, GraphemeBreak::extended_pictographic),
    (0x1F3FB, 0x1F3FF, GraphemeBreak::emoji_modifier),
    (0x1F400, 0x1F441, GraphemeBreak::extended_pictographic),
    (0x1F442, 0x1F443, GraphemeBreak::emoji_modifier_base),
    (0x1F444, 0x1F445, GraphemeBreak::extended_pictographic),
    (0x1F446, 0x1F450, GraphemeBreak::emoji_modifier_base),
    (0x1F451, 0x1F465, GraphemeBreak::extended_pictographic),
    (0x1F466, 0x1F478, GraphemeBreak::emoji_modifier_base),
    (0x1F479, 0x1F47B, GraphemeBreak::extended_pictographic),
    (0x1F47C, 0x1F47C, GraphemeBreak::emoji_modifier_base),
    (0x1F47D, 0x1F480, GraphemeBreak::extended_pictographic),
    (0x1F481, 0x1F483, GraphemeBreak::emoji_modifier_base),
    (0x1F484, 0x1F484, GraphemeBreak::extended_pictographic),
    (0x1F485, 0x1F487, GraphemeBreak::emoji_modifier_base),
    (0x1F488, 0x1F48E, GraphemeBreak::extended_pictographic),
    (0x1F48F, 0x1F48F, GraphemeBreak::emoji_modifier_base),
    (0x1F490, 0x1F490, GraphemeBreak::extended_pictographic),
    (0x1F491, 0x1F491, GraphemeBreak::emoji_modifier_base),
    (0x1F492, 0x1F4A9, GraphemeBreak::extended_pictographic),
    (0x1F4AA, 0x1F4AA, GraphemeBreak::emoji_modifier_base),
    (0x1F4AB, 0x1F4FD, GraphemeBreak::extended_pictographic),
    (0x1F4FF, 0x1F53D, GraphemeBreak::extended_pictographic),
    (0x1F549, 0x1F54E, GraphemeBreak::extended_pictographic),
    (0x1F550, 0x1F567, GraphemeBreak::extended_pictographic),
    (0x1F56F, 0x1F570, GraphemeBreak::extended_pictographic),
    (0x1F573, 0x1F573, GraphemeBreak::extended_pictographic),
    (0x1F574, 0x1F575, GraphemeBreak::emoji_modifier_base),
    (0x1F576, 0x1F579, GraphemeBreak::extended_pictographic),
    (0x1F57A, 0x1F57A, GraphemeBreak::emoji_modifier_base),
    (0x1F587, 0x1F587, GraphemeBreak::extended_pictographic),
    (0x1F58A, 0x1F58D, GraphemeBreak::extended_pictographic),
    (0x1F590, 0x1F590, GraphemeBreak::emoji_modifier_base),
    (0x1F595, 0x1F596, GraphemeBreak::emoji_modifier_base),
    (0x1F5A4, 0x1F5A5, GraphemeBreak::extended_pictographic),
    (0x1F5A8, 0x1F5A8, GraphemeBreak::extended_pictographic),
    (0x1F5B1, 0x1F5B2, GraphemeBreak::extended_pictographic),
    (0x1F5BC, 0x1F5BC, GraphemeBreak::extended_pictographic),
    (0x1F5C2, 0x1F5C4, GraphemeBreak::extended_pictographic),
    (0x1F5D1, 0x1F5D3, GraphemeBreak::extended_pictographic),
    (0x1F5DC, 0x1F5DE, GraphemeBreak::extended_pictographic),
    (0x1F5E1, 0x1F5E1, GraphemeBreak::extended_pictographic),
    (0x1F5E3, 0x1F5E3, GraphemeBreak::extended_pictographic),
    (0x1F5E8, 0x1F5E8, GraphemeBreak::extended_pictographic),
    (0x1F5EF, 0x1F5EF, GraphemeBreak::extended_pictographic),
    (0x1F5F3, 0x1F5F3, GraphemeBreak::extended_pictographic),
    (0x1F5FA, 0x1F644, GraphemeBreak::extended_pictographic),
    (0x1F645, 0x1F647, GraphemeBreak::emoji_modifier_base),
    (0x1F648, 0x1F64A, GraphemeBreak::extended_pictographic),
    (0x1F64B, 0x1F64F, GraphemeBreak::emoji_modifier_base),
    (0x1F680, 0x1F6A2, GraphemeBreak::extended_pictographic),
    (0x1F6A3, 0x1F6A3, GraphemeBreak::emoji_modifier_base),
    (0x1F6A4, 0x1F6B3, GraphemeBreak::extended_pictographic),
    (0x1F6B4, 0x1F6B6, GraphemeBreak::emoji_modifier_base),
    (0x1F6B7, 0x1F6BF, GraphemeBreak::extended_pictographic),
    (0x1F6C0, 0x1F6C0, GraphemeBreak::emoji_modifier_base),
    (0x1F6C1, 0x1F6C5, GraphemeBreak::extended_pictographic),
    (0x1F6CB, 0x1F6CB, GraphemeBreak::extended_pictographic),
    (0x1F6CC, 0x1F6CC, GraphemeBreak::emoji_modifier_base),
    (0x1F6CD, 0x1F6D2, GraphemeBreak::extended_pictographic),
    (0x1F6D5, 0x1F6E5, GraphemeBreak::extended_pictographic),
    (0x1F6E9, 0x1F6E9, GraphemeBreak::extended_pictographic),
    (0x1F6EB, 0x1F6F0, GraphemeBreak::extended_pictographic),
    (0x1F6F3, 0x1F6FF, GraphemeBreak::extended_pictographic),
    (0x1F7DC, 0x1F7F0, GraphemeBreak::extended_pictographic),
    (0x1F80C, 0x1F80F, GraphemeBreak::extended_pictographic),
    (0x1F848, 0x1F84F, GraphemeBreak::extended_pictographic),
    (0x1F85A, 0x1F85F, GraphemeBreak::extended_pictographic),
    (0x1F888, 0x1F88F, GraphemeBreak::extended_pictographic),
    (0x1F8AE, 0x1F8AF, GraphemeBreak::extended_pictographic),
    (0x1F8BC, 0x1F8BF, GraphemeBreak::extended_pictographic),
    (0x1F8C2, 0x1F8CF, GraphemeBreak::extended_pictographic),
    (0x1F8D9, 0x1F8FF, GraphemeBreak::extended_pictographic),
    (0x1F90C, 0x1F90C, GraphemeBreak::emoji_modifier_base),
    (0x1F90D, 0x1F90E, GraphemeBreak::extended_pictographic),
    (0x1F90F, 0x1F90F, GraphemeBreak::emoji_modifier_base),
    (0x1F910, 0x1F917, GraphemeBreak::extended_pictographic),
    (0x1F918, 0x1F91F, GraphemeBreak::emoji_modifier_base),
    (0x1F920, 0x1F925, GraphemeBreak::extended_pictographic),
    (0x1F926, 0x1F926, GraphemeBreak::emoji_modifier_base),
    (0x1F927, 0x1F92F, GraphemeBreak::extended_pictographic),
    (0x1F930, 0x1F939, GraphemeBreak::emoji_modifier_base),
    (0x1F93A, 0x1F93A, GraphemeBreak::extended_pictographic),
    (0x1F93C, 0x1F93E, GraphemeBreak::emoji_modifier_base),
    (0x1F93F, 0x1F945, GraphemeBreak::extended_pictographic),
    (0x1F947, 0x1F976, GraphemeBreak::extended_pictographic),
    (0x1F977, 0x1F977, GraphemeBreak::emoji_modifier_base),
    (0x1F978, 0x1F9B4, GraphemeBreak::extended_pictographic),
    (0x1F9B5, 0x1F9B6, GraphemeBreak::emoji_modifier_base),
    (0x1F9B7, 0x1F9B7, GraphemeBreak::extended_pictographic),
    (0x1F9B8, 0x1F9B9, GraphemeBreak::emoji_modifier_base),
    (0x1F9BA, 0x1F9BA, GraphemeBreak::extended_pictographic),
    (0x1F9BB, 0x1F9BB, GraphemeBreak::emoji_modifier_base),
    (0x1F9BC, 0x1F9CC, GraphemeBreak::extended_pictographic),
    (0x1F9CD, 0x1F9CF, GraphemeBreak::emoji_modifier_base),
    (0x1F9D0, 0x1F9D0, GraphemeBreak::extended_pictographic),
    (0x1F9D1, 0x1F9DD, GraphemeBreak::emoji_modifier_base),
    (0x1F9DE, 0x1F9FF, GraphemeBreak::extended_pictographic),
    (0x1FA58, 0x1FA5F, GraphemeBreak::extended_pictographic),
    (0x1FA6E, 0x1FAC2, GraphemeBreak::extended_pictographic),
    (0x1FAC3, 0x1FAC5, GraphemeBreak::emoji_modifier_base),
    (0x1FAC6, 0x1FAEF, GraphemeBreak::extended_pictographic),
    (0x1FAF0, 0x1FAFA, GraphemeBreak::emoji_modifier_base),
    (0x1FAFB, 0x1FAFF, GraphemeBreak::extended_pictographic),
    (0x1FC00, 0x1FFFD, GraphemeBreak::extended_pictographic),
    (0xE0000, 0xE001F, GraphemeBreak::control),
    (0xE0020, 0xE007F, GraphemeBreak::indic_conjunct_break_extend),
    (0xE0080, 0xE00FF, GraphemeBreak::control),
    (0xE0100, 0xE01EF, GraphemeBreak::indic_conjunct_break_extend),
    (0xE01F0, 0xE0FFF, GraphemeBreak::control),
];

const WCWIDTH_STANDALONE: &[(u32, u32, u8)] = &[
    (0x0000, 0x001F, 0),
    (0x007F, 0x009F, 0),
    (0x034F, 0x034F, 0),
    (0x061C, 0x061C, 0),
    (0x1100, 0x115E, 2),
    (0x115F, 0x1160, 0),
    (0x17B4, 0x17B5, 0),
    (0x180B, 0x180F, 0),
    (0x200B, 0x200F, 0),
    (0x2028, 0x202E, 0),
    (0x2060, 0x206F, 0),
    (0x20E3, 0x20E3, 2),
    (0x231A, 0x231B, 2),
    (0x2329, 0x232A, 2),
    (0x23E9, 0x23EC, 2),
    (0x23F0, 0x23F0, 2),
    (0x23F3, 0x23F3, 2),
    (0x25FD, 0x25FE, 2),
    (0x2614, 0x2615, 2),
    (0x2630, 0x2637, 2),
    (0x2648, 0x2653, 2),
    (0x267F, 0x267F, 2),
    (0x268A, 0x268F, 2),
    (0x2693, 0x2693, 2),
    (0x26A1, 0x26A1, 2),
    (0x26AA, 0x26AB, 2),
    (0x26BD, 0x26BE, 2),
    (0x26C4, 0x26C5, 2),
    (0x26CE, 0x26CE, 2),
    (0x26D4, 0x26D4, 2),
    (0x26EA, 0x26EA, 2),
    (0x26F2, 0x26F3, 2),
    (0x26F5, 0x26F5, 2),
    (0x26FA, 0x26FA, 2),
    (0x26FD, 0x26FD, 2),
    (0x2705, 0x2705, 2),
    (0x270A, 0x270B, 2),
    (0x2728, 0x2728, 2),
    (0x274C, 0x274C, 2),
    (0x274E, 0x274E, 2),
    (0x2753, 0x2755, 2),
    (0x2757, 0x2757, 2),
    (0x2795, 0x2797, 2),
    (0x27B0, 0x27B0, 2),
    (0x27BF, 0x27BF, 2),
    (0x2B1B, 0x2B1C, 2),
    (0x2B50, 0x2B50, 2),
    (0x2B55, 0x2B55, 2),
    (0x2E3A, 0x2E3A, 2),
    (0x2E3B, 0x2E3B, 3),
    (0x2E80, 0x2E99, 2),
    (0x2E9B, 0x2EF3, 2),
    (0x2F00, 0x2FD5, 2),
    (0x2FF0, 0x303E, 2),
    (0x3041, 0x3096, 2),
    (0x3099, 0x30FF, 2),
    (0x3105, 0x312F, 2),
    (0x3131, 0x3163, 2),
    (0x3164, 0x3164, 0),
    (0x3165, 0x318E, 2),
    (0x3190, 0x31E5, 2),
    (0x31EF, 0x321E, 2),
    (0x3220, 0x3247, 2),
    (0x3250, 0xA48C, 2),
    (0xA490, 0xA4C6, 2),
    (0xA960, 0xA97C, 2),
    (0xAC00, 0xD7A3, 2),
    (0xD800, 0xDFFF, 0),
    (0xF900, 0xFAFF, 2),
    (0xFE00, 0xFE0F, 0),
    (0xFE10, 0xFE19, 2),
    (0xFE30, 0xFE52, 2),
    (0xFE54, 0xFE66, 2),
    (0xFE68, 0xFE6B, 2),
    (0xFEFF, 0xFEFF, 0),
    (0xFF01, 0xFF60, 2),
    (0xFFA0, 0xFFA0, 0),
    (0xFFE0, 0xFFE6, 2),
    (0xFFF0, 0xFFF8, 0),
    (0x16FE0, 0x16FE4, 2),
    (0x16FF0, 0x16FF6, 2),
    (0x17000, 0x18CDA, 2),
    (0x18CFF, 0x18D20, 2),
    (0x18D80, 0x18DF2, 2),
    (0x18E00, 0x19191, 2),
    (0x191A0, 0x191D2, 2),
    (0x1AFF0, 0x1AFF3, 2),
    (0x1AFF5, 0x1AFFB, 2),
    (0x1AFFD, 0x1AFFE, 2),
    (0x1B000, 0x1B128, 2),
    (0x1B132, 0x1B132, 2),
    (0x1B150, 0x1B152, 2),
    (0x1B155, 0x1B155, 2),
    (0x1B164, 0x1B168, 2),
    (0x1B170, 0x1B2FB, 2),
    (0x1BCA0, 0x1BCA3, 0),
    (0x1D173, 0x1D17A, 0),
    (0x1D300, 0x1D356, 2),
    (0x1D360, 0x1D376, 2),
    (0x1F004, 0x1F004, 2),
    (0x1F0CF, 0x1F0CF, 2),
    (0x1F18E, 0x1F18E, 2),
    (0x1F191, 0x1F19A, 2),
    (0x1F1AE, 0x1F1AE, 2),
    (0x1F1E6, 0x1F202, 2),
    (0x1F210, 0x1F23B, 2),
    (0x1F240, 0x1F248, 2),
    (0x1F250, 0x1F251, 2),
    (0x1F260, 0x1F265, 2),
    (0x1F300, 0x1F320, 2),
    (0x1F32D, 0x1F335, 2),
    (0x1F337, 0x1F37C, 2),
    (0x1F37E, 0x1F393, 2),
    (0x1F3A0, 0x1F3CA, 2),
    (0x1F3CF, 0x1F3D3, 2),
    (0x1F3E0, 0x1F3F0, 2),
    (0x1F3F4, 0x1F3F4, 2),
    (0x1F3F8, 0x1F43E, 2),
    (0x1F440, 0x1F440, 2),
    (0x1F442, 0x1F4FC, 2),
    (0x1F4FF, 0x1F53D, 2),
    (0x1F54B, 0x1F54E, 2),
    (0x1F550, 0x1F567, 2),
    (0x1F57A, 0x1F57A, 2),
    (0x1F595, 0x1F596, 2),
    (0x1F5A4, 0x1F5A4, 2),
    (0x1F5FB, 0x1F64F, 2),
    (0x1F680, 0x1F6C5, 2),
    (0x1F6CC, 0x1F6CC, 2),
    (0x1F6D0, 0x1F6D2, 2),
    (0x1F6D5, 0x1F6D9, 2),
    (0x1F6DC, 0x1F6DF, 2),
    (0x1F6EB, 0x1F6EC, 2),
    (0x1F6F4, 0x1F6FC, 2),
    (0x1F7DA, 0x1F7DA, 2),
    (0x1F7E0, 0x1F7EB, 2),
    (0x1F7F0, 0x1F7F0, 2),
    (0x1F90C, 0x1F93A, 2),
    (0x1F93C, 0x1F945, 2),
    (0x1F947, 0x1F9FF, 2),
    (0x1FA70, 0x1FA7C, 2),
    (0x1FA80, 0x1FAC6, 2),
    (0x1FAC8, 0x1FAC8, 2),
    (0x1FACC, 0x1FADD, 2),
    (0x1FADF, 0x1FAEB, 2),
    (0x1FAEF, 0x1FAFA, 2),
    (0x20000, 0x2FFFD, 2),
    (0x30000, 0x3FFFD, 2),
    (0xE0000, 0xE0FFF, 0),
];

const WCWIDTH_ZERO_IN_GRAPHEME: &[(u32, u32)] = &[
    (0x0000, 0x001F),
    (0x007F, 0x009F),
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C9),
    (0x0600, 0x0605),
    (0x0610, 0x061A),
    (0x061C, 0x061C),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DD),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x070F, 0x070F),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0890, 0x0891),
    (0x0897, 0x089F),
    (0x08CA, 0x0902),
    (0x093A, 0x093A),
    (0x093C, 0x093C),
    (0x0941, 0x0948),
    (0x094D, 0x094D),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0981),
    (0x09BC, 0x09BC),
    (0x09C1, 0x09C4),
    (0x09CD, 0x09CD),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A02),
    (0x0A3C, 0x0A3C),
    (0x0A41, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A82),
    (0x0ABC, 0x0ABC),
    (0x0AC1, 0x0AC5),
    (0x0AC7, 0x0AC8),
    (0x0ACD, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B01),
    (0x0B3C, 0x0B3C),
    (0x0B3F, 0x0B3F),
    (0x0B41, 0x0B44),
    (0x0B4D, 0x0B4D),
    (0x0B53, 0x0B56),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BC0, 0x0BC0),
    (0x0BCD, 0x0BCD),
    (0x0C00, 0x0C00),
    (0x0C04, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C40),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C81),
    (0x0CBC, 0x0CBC),
    (0x0CBF, 0x0CBF),
    (0x0CC6, 0x0CC6),
    (0x0CCC, 0x0CCD),
    (0x0CE2, 0x0CE3),
    (0x0D00, 0x0D01),
    (0x0D3B, 0x0D3C),
    (0x0D41, 0x0D44),
    (0x0D4D, 0x0D4E),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D81),
    (0x0DCA, 0x0DCA),
    (0x0DD2, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F71, 0x0F7E),
    (0x0F80, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102D, 0x1030),
    (0x1032, 0x1037),
    (0x1039, 0x103A),
    (0x103D, 0x103E),
    (0x1058, 0x1059),
    (0x105E, 0x1060),
    (0x1071, 0x1074),
    (0x1082, 0x1082),
    (0x1085, 0x1086),
    (0x108D, 0x108D),
    (0x109D, 0x109D),
    (0x115F, 0x11FF),
    (0x135D, 0x135F),
    (0x1712, 0x1714),
    (0x1732, 0x1733),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17B5),
    (0x17B7, 0x17BD),
    (0x17C6, 0x17C6),
    (0x17C9, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x1922),
    (0x1927, 0x1928),
    (0x1932, 0x1932),
    (0x1939, 0x193B),
    (0x1A17, 0x1A18),
    (0x1A1B, 0x1A1B),
    (0x1A56, 0x1A56),
    (0x1A58, 0x1A5E),
    (0x1A60, 0x1A60),
    (0x1A62, 0x1A62),
    (0x1A65, 0x1A6C),
    (0x1A73, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1AF0),
    (0x1B00, 0x1B03),
    (0x1B34, 0x1B34),
    (0x1B36, 0x1B3A),
    (0x1B3C, 0x1B3C),
    (0x1B42, 0x1B42),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B81),
    (0x1BA2, 0x1BA5),
    (0x1BA8, 0x1BA9),
    (0x1BAB, 0x1BAD),
    (0x1BE6, 0x1BE6),
    (0x1BE8, 0x1BE9),
    (0x1BED, 0x1BED),
    (0x1BEF, 0x1BF1),
    (0x1C2C, 0x1C33),
    (0x1C36, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE0),
    (0x1CE2, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF8, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x200B, 0x200F),
    (0x2028, 0x202E),
    (0x2060, 0x206F),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302D),
    (0x3099, 0x309A),
    (0x3164, 0x3164),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA825, 0xA826),
    (0xA82C, 0xA82C),
    (0xA8C4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA951),
    (0xA980, 0xA982),
    (0xA9B3, 0xA9B3),
    (0xA9B6, 0xA9B9),
    (0xA9BC, 0xA9BD),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA2E),
    (0xAA31, 0xAA32),
    (0xAA35, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4C),
    (0xAA7C, 0xAA7C),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEC, 0xAAED),
    (0xAAF6, 0xAAF6),
    (0xABE5, 0xABE5),
    (0xABE8, 0xABE8),
    (0xABED, 0xABED),
    (0xD7B0, 0xD7C6),
    (0xD7CB, 0xD7FB),
    (0xD800, 0xDFFF),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFF8),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10D69, 0x10D6D),
    (0x10EAB, 0x10EAC),
    (0x10ECB, 0x10ECF),
    (0x10EF0, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11001, 0x11001),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11081),
    (0x110B3, 0x110B6),
    (0x110B9, 0x110BA),
    (0x110BD, 0x110BD),
    (0x110C2, 0x110C2),
    (0x110CD, 0x110CD),
    (0x11100, 0x11102),
    (0x11127, 0x1112B),
    (0x1112D, 0x11134),
    (0x11173, 0x11173),
    (0x11180, 0x11181),
    (0x111B6, 0x111BE),
    (0x111C2, 0x111C3),
    (0x111C9, 0x111CC),
    (0x111CF, 0x111CF),
    (0x1122F, 0x11231),
    (0x11234, 0x11234),
    (0x11236, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112DF),
    (0x112E3, 0x112EA),
    (0x11300, 0x11301),
    (0x1133B, 0x1133C),
    (0x11340, 0x11340),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x113BB, 0x113C0),
    (0x113CE, 0x113CE),
    (0x113D0, 0x113D2),
    (0x113E1, 0x113E2),
    (0x11438, 0x1143F),
    (0x11442, 0x11444),
    (0x11446, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B3, 0x114B8),
    (0x114BA, 0x114BA),
    (0x114BF, 0x114C0),
    (0x114C2, 0x114C3),
    (0x115B2, 0x115B5),
    (0x115BC, 0x115BD),
    (0x115BF, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11633, 0x1163A),
    (0x1163D, 0x1163D),
    (0x1163F, 0x11640),
    (0x116AB, 0x116AB),
    (0x116AD, 0x116AD),
    (0x116B0, 0x116B5),
    (0x116B7, 0x116B7),
    (0x1171D, 0x1171D),
    (0x1171F, 0x1171F),
    (0x11722, 0x11725),
    (0x11727, 0x1172B),
    (0x1182F, 0x11837),
    (0x11839, 0x1183A),
    (0x1193B, 0x1193C),
    (0x1193E, 0x1193F),
    (0x11941, 0x11941),
    (0x11943, 0x11943),
    (0x119D4, 0x119D7),
    (0x119DA, 0x119DB),
    (0x119E0, 0x119E0),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A38),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A56),
    (0x11A59, 0x11A5B),
    (0x11A84, 0x11A96),
    (0x11A98, 0x11A99),
    (0x11B60, 0x11B60),
    (0x11B62, 0x11B64),
    (0x11B66, 0x11B66),
    (0x11C30, 0x11C36),
    (0x11C38, 0x11C3D),
    (0x11C3F, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CAA, 0x11CB0),
    (0x11CB2, 0x11CB3),
    (0x11CB5, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D47),
    (0x11D90, 0x11D91),
    (0x11D95, 0x11D95),
    (0x11D97, 0x11D97),
    (0x11DF0, 0x11DF0),
    (0x11EF3, 0x11EF4),
    (0x11F00, 0x11F02),
    (0x11F36, 0x11F3A),
    (0x11F40, 0x11F40),
    (0x11F42, 0x11F42),
    (0x11F5A, 0x11F5A),
    (0x13440, 0x13440),
    (0x13447, 0x13455),
    (0x1611E, 0x16129),
    (0x1612D, 0x1612F),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16D63, 0x16D63),
    (0x16D67, 0x16D6A),
    (0x16F4F, 0x16F4F),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x1BC9D, 0x1BC9E),
    (0x1BCA0, 0x1BCA3),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D127, 0x1D128),
    (0x1D167, 0x1D169),
    (0x1D173, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1D25B, 0x1D25C),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E5EE, 0x1E5EF),
    (0x1E6E3, 0x1E6E3),
    (0x1E6E6, 0x1E6E6),
    (0x1E6EE, 0x1E6EF),
    (0x1E6F5, 0x1E6F5),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0x1F3FB, 0x1F3FF),
    (0xE0000, 0xE0FFF),
];

const EMOJI_VS_BASE: &[(u32, u32)] = &[
    (0x0023, 0x0023),
    (0x002A, 0x002A),
    (0x0030, 0x0039),
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2604),
    (0x260E, 0x260E),
    (0x2611, 0x2611),
    (0x2614, 0x2615),
    (0x2618, 0x2618),
    (0x261D, 0x261D),
    (0x2620, 0x2620),
    (0x2622, 0x2623),
    (0x2626, 0x2626),
    (0x262A, 0x262A),
    (0x262E, 0x262F),
    (0x2638, 0x263A),
    (0x2640, 0x2640),
    (0x2642, 0x2642),
    (0x2648, 0x2653),
    (0x265F, 0x2660),
    (0x2663, 0x2663),
    (0x2665, 0x2666),
    (0x2668, 0x2668),
    (0x267B, 0x267B),
    (0x267E, 0x267F),
    (0x2692, 0x2697),
    (0x2699, 0x2699),
    (0x269B, 0x269C),
    (0x26A0, 0x26A1),
    (0x26A7, 0x26A7),
    (0x26AA, 0x26AB),
    (0x26B0, 0x26B1),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26C8, 0x26C8),
    (0x26CE, 0x26CF),
    (0x26D1, 0x26D1),
    (0x26D3, 0x26D4),
    (0x26E9, 0x26EA),
    (0x26F0, 0x26F5),
    (0x26F7, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2702, 0x2702),
    (0x2705, 0x2705),
    (0x2708, 0x270D),
    (0x270F, 0x270F),
    (0x2712, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2764),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F004, 0x1F004),
    (0x1F170, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F202, 0x1F202),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F237, 0x1F237),
    (0x1F30D, 0x1F30F),
    (0x1F315, 0x1F315),
    (0x1F31C, 0x1F31C),
    (0x1F321, 0x1F321),
    (0x1F324, 0x1F32C),
    (0x1F336, 0x1F336),
    (0x1F378, 0x1F378),
    (0x1F37D, 0x1F37D),
    (0x1F393, 0x1F393),
    (0x1F396, 0x1F397),
    (0x1F399, 0x1F39B),
    (0x1F39E, 0x1F39F),
    (0x1F3A7, 0x1F3A7),
    (0x1F3AC, 0x1F3AE),
    (0x1F3C2, 0x1F3C2),
    (0x1F3C4, 0x1F3C4),
    (0x1F3C6, 0x1F3C6),
    (0x1F3CA, 0x1F3CE),
    (0x1F3D4, 0x1F3E0),
    (0x1F3ED, 0x1F3ED),
    (0x1F3F3, 0x1F3F3),
    (0x1F3F5, 0x1F3F5),
    (0x1F3F7, 0x1F3F7),
    (0x1F408, 0x1F408),
    (0x1F415, 0x1F415),
    (0x1F41F, 0x1F41F),
    (0x1F426, 0x1F426),
    (0x1F43F, 0x1F43F),
    (0x1F441, 0x1F442),
    (0x1F446, 0x1F449),
    (0x1F44D, 0x1F44E),
    (0x1F453, 0x1F453),
    (0x1F46A, 0x1F46A),
    (0x1F47D, 0x1F47D),
    (0x1F4A3, 0x1F4A3),
    (0x1F4B0, 0x1F4B0),
    (0x1F4B3, 0x1F4B3),
    (0x1F4BB, 0x1F4BB),
    (0x1F4BF, 0x1F4BF),
    (0x1F4CB, 0x1F4CB),
    (0x1F4DA, 0x1F4DA),
    (0x1F4DF, 0x1F4DF),
    (0x1F4E4, 0x1F4E6),
    (0x1F4EA, 0x1F4ED),
    (0x1F4F7, 0x1F4F7),
    (0x1F4F9, 0x1F4FB),
    (0x1F4FD, 0x1F4FD),
    (0x1F508, 0x1F508),
    (0x1F50D, 0x1F50D),
    (0x1F512, 0x1F513),
    (0x1F549, 0x1F54A),
    (0x1F550, 0x1F567),
    (0x1F56F, 0x1F570),
    (0x1F573, 0x1F579),
    (0x1F587, 0x1F587),
    (0x1F58A, 0x1F58D),
    (0x1F590, 0x1F590),
    (0x1F5A5, 0x1F5A5),
    (0x1F5A8, 0x1F5A8),
    (0x1F5B1, 0x1F5B2),
    (0x1F5BC, 0x1F5BC),
    (0x1F5C2, 0x1F5C4),
    (0x1F5D1, 0x1F5D3),
    (0x1F5DC, 0x1F5DE),
    (0x1F5E1, 0x1F5E1),
    (0x1F5E3, 0x1F5E3),
    (0x1F5E8, 0x1F5E8),
    (0x1F5EF, 0x1F5EF),
    (0x1F5F3, 0x1F5F3),
    (0x1F5FA, 0x1F5FA),
    (0x1F610, 0x1F610),
    (0x1F687, 0x1F687),
    (0x1F68D, 0x1F68D),
    (0x1F691, 0x1F691),
    (0x1F694, 0x1F694),
    (0x1F698, 0x1F698),
    (0x1F6AD, 0x1F6AD),
    (0x1F6B2, 0x1F6B2),
    (0x1F6B9, 0x1F6BA),
    (0x1F6BC, 0x1F6BC),
    (0x1F6CB, 0x1F6CB),
    (0x1F6CD, 0x1F6CF),
    (0x1F6E0, 0x1F6E5),
    (0x1F6E9, 0x1F6E9),
    (0x1F6F0, 0x1F6F0),
    (0x1F6F3, 0x1F6F3),
];

const EMOJI_MODIFIER_BASE: &[(u32, u32)] = &[
    (0x261D, 0x261D),
    (0x26F9, 0x26F9),
    (0x270A, 0x270D),
    (0x1F385, 0x1F385),
    (0x1F3C2, 0x1F3C4),
    (0x1F3C7, 0x1F3C7),
    (0x1F3CA, 0x1F3CC),
    (0x1F442, 0x1F443),
    (0x1F446, 0x1F450),
    (0x1F466, 0x1F478),
    (0x1F47C, 0x1F47C),
    (0x1F481, 0x1F483),
    (0x1F485, 0x1F487),
    (0x1F48F, 0x1F48F),
    (0x1F491, 0x1F491),
    (0x1F4AA, 0x1F4AA),
    (0x1F574, 0x1F575),
    (0x1F57A, 0x1F57A),
    (0x1F590, 0x1F590),
    (0x1F595, 0x1F596),
    (0x1F645, 0x1F647),
    (0x1F64B, 0x1F64F),
    (0x1F6A3, 0x1F6A3),
    (0x1F6B4, 0x1F6B6),
    (0x1F6C0, 0x1F6C0),
    (0x1F6CC, 0x1F6CC),
    (0x1F90C, 0x1F90C),
    (0x1F90F, 0x1F90F),
    (0x1F918, 0x1F91F),
    (0x1F926, 0x1F926),
    (0x1F930, 0x1F939),
    (0x1F93C, 0x1F93E),
    (0x1F977, 0x1F977),
    (0x1F9B5, 0x1F9B6),
    (0x1F9B8, 0x1F9B9),
    (0x1F9BB, 0x1F9BB),
    (0x1F9CD, 0x1F9CF),
    (0x1F9D1, 0x1F9DD),
    (0x1FAC3, 0x1FAC5),
    (0x1FAF0, 0x1FAFA),
];

// Full case folding entries: (code point, pool offset, length). Sorted
// by code point. Entries whose mapping is just the code point itself are
// omitted.
const CASE_FOLDING_FULL: &[(u32, u32, u8)] = &[
    (0x0041, 0, 1),
    (0x0042, 1, 1),
    (0x0043, 2, 1),
    (0x0044, 3, 1),
    (0x0045, 4, 1),
    (0x0046, 5, 1),
    (0x0047, 6, 1),
    (0x0048, 7, 1),
    (0x0049, 8, 1),
    (0x004A, 9, 1),
    (0x004B, 10, 1),
    (0x004C, 11, 1),
    (0x004D, 12, 1),
    (0x004E, 13, 1),
    (0x004F, 14, 1),
    (0x0050, 15, 1),
    (0x0051, 16, 1),
    (0x0052, 17, 1),
    (0x0053, 18, 1),
    (0x0054, 19, 1),
    (0x0055, 20, 1),
    (0x0056, 21, 1),
    (0x0057, 22, 1),
    (0x0058, 23, 1),
    (0x0059, 24, 1),
    (0x005A, 25, 1),
    (0x00B5, 26, 1),
    (0x00C0, 27, 1),
    (0x00C1, 28, 1),
    (0x00C2, 29, 1),
    (0x00C3, 30, 1),
    (0x00C4, 31, 1),
    (0x00C5, 32, 1),
    (0x00C6, 33, 1),
    (0x00C7, 34, 1),
    (0x00C8, 35, 1),
    (0x00C9, 36, 1),
    (0x00CA, 37, 1),
    (0x00CB, 38, 1),
    (0x00CC, 39, 1),
    (0x00CD, 40, 1),
    (0x00CE, 41, 1),
    (0x00CF, 42, 1),
    (0x00D0, 43, 1),
    (0x00D1, 44, 1),
    (0x00D2, 45, 1),
    (0x00D3, 46, 1),
    (0x00D4, 47, 1),
    (0x00D5, 48, 1),
    (0x00D6, 49, 1),
    (0x00D8, 50, 1),
    (0x00D9, 51, 1),
    (0x00DA, 52, 1),
    (0x00DB, 53, 1),
    (0x00DC, 54, 1),
    (0x00DD, 55, 1),
    (0x00DE, 56, 1),
    (0x00DF, 57, 2),
    (0x0100, 59, 1),
    (0x0102, 60, 1),
    (0x0104, 61, 1),
    (0x0106, 62, 1),
    (0x0108, 63, 1),
    (0x010A, 64, 1),
    (0x010C, 65, 1),
    (0x010E, 66, 1),
    (0x0110, 67, 1),
    (0x0112, 68, 1),
    (0x0114, 69, 1),
    (0x0116, 70, 1),
    (0x0118, 71, 1),
    (0x011A, 72, 1),
    (0x011C, 73, 1),
    (0x011E, 74, 1),
    (0x0120, 75, 1),
    (0x0122, 76, 1),
    (0x0124, 77, 1),
    (0x0126, 78, 1),
    (0x0128, 79, 1),
    (0x012A, 80, 1),
    (0x012C, 81, 1),
    (0x012E, 82, 1),
    (0x0130, 83, 2),
    (0x0132, 85, 1),
    (0x0134, 86, 1),
    (0x0136, 87, 1),
    (0x0139, 88, 1),
    (0x013B, 89, 1),
    (0x013D, 90, 1),
    (0x013F, 91, 1),
    (0x0141, 92, 1),
    (0x0143, 93, 1),
    (0x0145, 94, 1),
    (0x0147, 95, 1),
    (0x0149, 96, 2),
    (0x014A, 98, 1),
    (0x014C, 99, 1),
    (0x014E, 100, 1),
    (0x0150, 101, 1),
    (0x0152, 102, 1),
    (0x0154, 103, 1),
    (0x0156, 104, 1),
    (0x0158, 105, 1),
    (0x015A, 106, 1),
    (0x015C, 107, 1),
    (0x015E, 108, 1),
    (0x0160, 109, 1),
    (0x0162, 110, 1),
    (0x0164, 111, 1),
    (0x0166, 112, 1),
    (0x0168, 113, 1),
    (0x016A, 114, 1),
    (0x016C, 115, 1),
    (0x016E, 116, 1),
    (0x0170, 117, 1),
    (0x0172, 118, 1),
    (0x0174, 119, 1),
    (0x0176, 120, 1),
    (0x0178, 121, 1),
    (0x0179, 122, 1),
    (0x017B, 123, 1),
    (0x017D, 124, 1),
    (0x017F, 125, 1),
    (0x0181, 126, 1),
    (0x0182, 127, 1),
    (0x0184, 128, 1),
    (0x0186, 129, 1),
    (0x0187, 130, 1),
    (0x0189, 131, 1),
    (0x018A, 132, 1),
    (0x018B, 133, 1),
    (0x018E, 134, 1),
    (0x018F, 135, 1),
    (0x0190, 136, 1),
    (0x0191, 137, 1),
    (0x0193, 138, 1),
    (0x0194, 139, 1),
    (0x0196, 140, 1),
    (0x0197, 141, 1),
    (0x0198, 142, 1),
    (0x019C, 143, 1),
    (0x019D, 144, 1),
    (0x019F, 145, 1),
    (0x01A0, 146, 1),
    (0x01A2, 147, 1),
    (0x01A4, 148, 1),
    (0x01A6, 149, 1),
    (0x01A7, 150, 1),
    (0x01A9, 151, 1),
    (0x01AC, 152, 1),
    (0x01AE, 153, 1),
    (0x01AF, 154, 1),
    (0x01B1, 155, 1),
    (0x01B2, 156, 1),
    (0x01B3, 157, 1),
    (0x01B5, 158, 1),
    (0x01B7, 159, 1),
    (0x01B8, 160, 1),
    (0x01BC, 161, 1),
    (0x01C4, 162, 1),
    (0x01C5, 163, 1),
    (0x01C7, 164, 1),
    (0x01C8, 165, 1),
    (0x01CA, 166, 1),
    (0x01CB, 167, 1),
    (0x01CD, 168, 1),
    (0x01CF, 169, 1),
    (0x01D1, 170, 1),
    (0x01D3, 171, 1),
    (0x01D5, 172, 1),
    (0x01D7, 173, 1),
    (0x01D9, 174, 1),
    (0x01DB, 175, 1),
    (0x01DE, 176, 1),
    (0x01E0, 177, 1),
    (0x01E2, 178, 1),
    (0x01E4, 179, 1),
    (0x01E6, 180, 1),
    (0x01E8, 181, 1),
    (0x01EA, 182, 1),
    (0x01EC, 183, 1),
    (0x01EE, 184, 1),
    (0x01F0, 185, 2),
    (0x01F1, 187, 1),
    (0x01F2, 188, 1),
    (0x01F4, 189, 1),
    (0x01F6, 190, 1),
    (0x01F7, 191, 1),
    (0x01F8, 192, 1),
    (0x01FA, 193, 1),
    (0x01FC, 194, 1),
    (0x01FE, 195, 1),
    (0x0200, 196, 1),
    (0x0202, 197, 1),
    (0x0204, 198, 1),
    (0x0206, 199, 1),
    (0x0208, 200, 1),
    (0x020A, 201, 1),
    (0x020C, 202, 1),
    (0x020E, 203, 1),
    (0x0210, 204, 1),
    (0x0212, 205, 1),
    (0x0214, 206, 1),
    (0x0216, 207, 1),
    (0x0218, 208, 1),
    (0x021A, 209, 1),
    (0x021C, 210, 1),
    (0x021E, 211, 1),
    (0x0220, 212, 1),
    (0x0222, 213, 1),
    (0x0224, 214, 1),
    (0x0226, 215, 1),
    (0x0228, 216, 1),
    (0x022A, 217, 1),
    (0x022C, 218, 1),
    (0x022E, 219, 1),
    (0x0230, 220, 1),
    (0x0232, 221, 1),
    (0x023A, 222, 1),
    (0x023B, 223, 1),
    (0x023D, 224, 1),
    (0x023E, 225, 1),
    (0x0241, 226, 1),
    (0x0243, 227, 1),
    (0x0244, 228, 1),
    (0x0245, 229, 1),
    (0x0246, 230, 1),
    (0x0248, 231, 1),
    (0x024A, 232, 1),
    (0x024C, 233, 1),
    (0x024E, 234, 1),
    (0x0345, 235, 1),
    (0x0370, 236, 1),
    (0x0372, 237, 1),
    (0x0376, 238, 1),
    (0x037F, 239, 1),
    (0x0386, 240, 1),
    (0x0388, 241, 1),
    (0x0389, 242, 1),
    (0x038A, 243, 1),
    (0x038C, 244, 1),
    (0x038E, 245, 1),
    (0x038F, 246, 1),
    (0x0390, 247, 3),
    (0x0391, 250, 1),
    (0x0392, 251, 1),
    (0x0393, 252, 1),
    (0x0394, 253, 1),
    (0x0395, 254, 1),
    (0x0396, 255, 1),
    (0x0397, 256, 1),
    (0x0398, 257, 1),
    (0x0399, 258, 1),
    (0x039A, 259, 1),
    (0x039B, 260, 1),
    (0x039C, 261, 1),
    (0x039D, 262, 1),
    (0x039E, 263, 1),
    (0x039F, 264, 1),
    (0x03A0, 265, 1),
    (0x03A1, 266, 1),
    (0x03A3, 267, 1),
    (0x03A4, 268, 1),
    (0x03A5, 269, 1),
    (0x03A6, 270, 1),
    (0x03A7, 271, 1),
    (0x03A8, 272, 1),
    (0x03A9, 273, 1),
    (0x03AA, 274, 1),
    (0x03AB, 275, 1),
    (0x03B0, 276, 3),
    (0x03C2, 279, 1),
    (0x03CF, 280, 1),
    (0x03D0, 281, 1),
    (0x03D1, 282, 1),
    (0x03D5, 283, 1),
    (0x03D6, 284, 1),
    (0x03D8, 285, 1),
    (0x03DA, 286, 1),
    (0x03DC, 287, 1),
    (0x03DE, 288, 1),
    (0x03E0, 289, 1),
    (0x03E2, 290, 1),
    (0x03E4, 291, 1),
    (0x03E6, 292, 1),
    (0x03E8, 293, 1),
    (0x03EA, 294, 1),
    (0x03EC, 295, 1),
    (0x03EE, 296, 1),
    (0x03F0, 297, 1),
    (0x03F1, 298, 1),
    (0x03F4, 299, 1),
    (0x03F5, 300, 1),
    (0x03F7, 301, 1),
    (0x03F9, 302, 1),
    (0x03FA, 303, 1),
    (0x03FD, 304, 1),
    (0x03FE, 305, 1),
    (0x03FF, 306, 1),
    (0x0400, 307, 1),
    (0x0401, 308, 1),
    (0x0402, 309, 1),
    (0x0403, 310, 1),
    (0x0404, 311, 1),
    (0x0405, 312, 1),
    (0x0406, 313, 1),
    (0x0407, 314, 1),
    (0x0408, 315, 1),
    (0x0409, 316, 1),
    (0x040A, 317, 1),
    (0x040B, 318, 1),
    (0x040C, 319, 1),
    (0x040D, 320, 1),
    (0x040E, 321, 1),
    (0x040F, 322, 1),
    (0x0410, 323, 1),
    (0x0411, 324, 1),
    (0x0412, 325, 1),
    (0x0413, 326, 1),
    (0x0414, 327, 1),
    (0x0415, 328, 1),
    (0x0416, 329, 1),
    (0x0417, 330, 1),
    (0x0418, 331, 1),
    (0x0419, 332, 1),
    (0x041A, 333, 1),
    (0x041B, 334, 1),
    (0x041C, 335, 1),
    (0x041D, 336, 1),
    (0x041E, 337, 1),
    (0x041F, 338, 1),
    (0x0420, 339, 1),
    (0x0421, 340, 1),
    (0x0422, 341, 1),
    (0x0423, 342, 1),
    (0x0424, 343, 1),
    (0x0425, 344, 1),
    (0x0426, 345, 1),
    (0x0427, 346, 1),
    (0x0428, 347, 1),
    (0x0429, 348, 1),
    (0x042A, 349, 1),
    (0x042B, 350, 1),
    (0x042C, 351, 1),
    (0x042D, 352, 1),
    (0x042E, 353, 1),
    (0x042F, 354, 1),
    (0x0460, 355, 1),
    (0x0462, 356, 1),
    (0x0464, 357, 1),
    (0x0466, 358, 1),
    (0x0468, 359, 1),
    (0x046A, 360, 1),
    (0x046C, 361, 1),
    (0x046E, 362, 1),
    (0x0470, 363, 1),
    (0x0472, 364, 1),
    (0x0474, 365, 1),
    (0x0476, 366, 1),
    (0x0478, 367, 1),
    (0x047A, 368, 1),
    (0x047C, 369, 1),
    (0x047E, 370, 1),
    (0x0480, 371, 1),
    (0x048A, 372, 1),
    (0x048C, 373, 1),
    (0x048E, 374, 1),
    (0x0490, 375, 1),
    (0x0492, 376, 1),
    (0x0494, 377, 1),
    (0x0496, 378, 1),
    (0x0498, 379, 1),
    (0x049A, 380, 1),
    (0x049C, 381, 1),
    (0x049E, 382, 1),
    (0x04A0, 383, 1),
    (0x04A2, 384, 1),
    (0x04A4, 385, 1),
    (0x04A6, 386, 1),
    (0x04A8, 387, 1),
    (0x04AA, 388, 1),
    (0x04AC, 389, 1),
    (0x04AE, 390, 1),
    (0x04B0, 391, 1),
    (0x04B2, 392, 1),
    (0x04B4, 393, 1),
    (0x04B6, 394, 1),
    (0x04B8, 395, 1),
    (0x04BA, 396, 1),
    (0x04BC, 397, 1),
    (0x04BE, 398, 1),
    (0x04C0, 399, 1),
    (0x04C1, 400, 1),
    (0x04C3, 401, 1),
    (0x04C5, 402, 1),
    (0x04C7, 403, 1),
    (0x04C9, 404, 1),
    (0x04CB, 405, 1),
    (0x04CD, 406, 1),
    (0x04D0, 407, 1),
    (0x04D2, 408, 1),
    (0x04D4, 409, 1),
    (0x04D6, 410, 1),
    (0x04D8, 411, 1),
    (0x04DA, 412, 1),
    (0x04DC, 413, 1),
    (0x04DE, 414, 1),
    (0x04E0, 415, 1),
    (0x04E2, 416, 1),
    (0x04E4, 417, 1),
    (0x04E6, 418, 1),
    (0x04E8, 419, 1),
    (0x04EA, 420, 1),
    (0x04EC, 421, 1),
    (0x04EE, 422, 1),
    (0x04F0, 423, 1),
    (0x04F2, 424, 1),
    (0x04F4, 425, 1),
    (0x04F6, 426, 1),
    (0x04F8, 427, 1),
    (0x04FA, 428, 1),
    (0x04FC, 429, 1),
    (0x04FE, 430, 1),
    (0x0500, 431, 1),
    (0x0502, 432, 1),
    (0x0504, 433, 1),
    (0x0506, 434, 1),
    (0x0508, 435, 1),
    (0x050A, 436, 1),
    (0x050C, 437, 1),
    (0x050E, 438, 1),
    (0x0510, 439, 1),
    (0x0512, 440, 1),
    (0x0514, 441, 1),
    (0x0516, 442, 1),
    (0x0518, 443, 1),
    (0x051A, 444, 1),
    (0x051C, 445, 1),
    (0x051E, 446, 1),
    (0x0520, 447, 1),
    (0x0522, 448, 1),
    (0x0524, 449, 1),
    (0x0526, 450, 1),
    (0x0528, 451, 1),
    (0x052A, 452, 1),
    (0x052C, 453, 1),
    (0x052E, 454, 1),
    (0x0531, 455, 1),
    (0x0532, 456, 1),
    (0x0533, 457, 1),
    (0x0534, 458, 1),
    (0x0535, 459, 1),
    (0x0536, 460, 1),
    (0x0537, 461, 1),
    (0x0538, 462, 1),
    (0x0539, 463, 1),
    (0x053A, 464, 1),
    (0x053B, 465, 1),
    (0x053C, 466, 1),
    (0x053D, 467, 1),
    (0x053E, 468, 1),
    (0x053F, 469, 1),
    (0x0540, 470, 1),
    (0x0541, 471, 1),
    (0x0542, 472, 1),
    (0x0543, 473, 1),
    (0x0544, 474, 1),
    (0x0545, 475, 1),
    (0x0546, 476, 1),
    (0x0547, 477, 1),
    (0x0548, 478, 1),
    (0x0549, 479, 1),
    (0x054A, 480, 1),
    (0x054B, 481, 1),
    (0x054C, 482, 1),
    (0x054D, 483, 1),
    (0x054E, 484, 1),
    (0x054F, 485, 1),
    (0x0550, 486, 1),
    (0x0551, 487, 1),
    (0x0552, 488, 1),
    (0x0553, 489, 1),
    (0x0554, 490, 1),
    (0x0555, 491, 1),
    (0x0556, 492, 1),
    (0x0587, 493, 2),
    (0x10A0, 495, 1),
    (0x10A1, 496, 1),
    (0x10A2, 497, 1),
    (0x10A3, 498, 1),
    (0x10A4, 499, 1),
    (0x10A5, 500, 1),
    (0x10A6, 501, 1),
    (0x10A7, 502, 1),
    (0x10A8, 503, 1),
    (0x10A9, 504, 1),
    (0x10AA, 505, 1),
    (0x10AB, 506, 1),
    (0x10AC, 507, 1),
    (0x10AD, 508, 1),
    (0x10AE, 509, 1),
    (0x10AF, 510, 1),
    (0x10B0, 511, 1),
    (0x10B1, 512, 1),
    (0x10B2, 513, 1),
    (0x10B3, 514, 1),
    (0x10B4, 515, 1),
    (0x10B5, 516, 1),
    (0x10B6, 517, 1),
    (0x10B7, 518, 1),
    (0x10B8, 519, 1),
    (0x10B9, 520, 1),
    (0x10BA, 521, 1),
    (0x10BB, 522, 1),
    (0x10BC, 523, 1),
    (0x10BD, 524, 1),
    (0x10BE, 525, 1),
    (0x10BF, 526, 1),
    (0x10C0, 527, 1),
    (0x10C1, 528, 1),
    (0x10C2, 529, 1),
    (0x10C3, 530, 1),
    (0x10C4, 531, 1),
    (0x10C5, 532, 1),
    (0x10C7, 533, 1),
    (0x10CD, 534, 1),
    (0x13F8, 535, 1),
    (0x13F9, 536, 1),
    (0x13FA, 537, 1),
    (0x13FB, 538, 1),
    (0x13FC, 539, 1),
    (0x13FD, 540, 1),
    (0x1C80, 541, 1),
    (0x1C81, 542, 1),
    (0x1C82, 543, 1),
    (0x1C83, 544, 1),
    (0x1C84, 545, 1),
    (0x1C85, 546, 1),
    (0x1C86, 547, 1),
    (0x1C87, 548, 1),
    (0x1C88, 549, 1),
    (0x1C89, 550, 1),
    (0x1C90, 551, 1),
    (0x1C91, 552, 1),
    (0x1C92, 553, 1),
    (0x1C93, 554, 1),
    (0x1C94, 555, 1),
    (0x1C95, 556, 1),
    (0x1C96, 557, 1),
    (0x1C97, 558, 1),
    (0x1C98, 559, 1),
    (0x1C99, 560, 1),
    (0x1C9A, 561, 1),
    (0x1C9B, 562, 1),
    (0x1C9C, 563, 1),
    (0x1C9D, 564, 1),
    (0x1C9E, 565, 1),
    (0x1C9F, 566, 1),
    (0x1CA0, 567, 1),
    (0x1CA1, 568, 1),
    (0x1CA2, 569, 1),
    (0x1CA3, 570, 1),
    (0x1CA4, 571, 1),
    (0x1CA5, 572, 1),
    (0x1CA6, 573, 1),
    (0x1CA7, 574, 1),
    (0x1CA8, 575, 1),
    (0x1CA9, 576, 1),
    (0x1CAA, 577, 1),
    (0x1CAB, 578, 1),
    (0x1CAC, 579, 1),
    (0x1CAD, 580, 1),
    (0x1CAE, 581, 1),
    (0x1CAF, 582, 1),
    (0x1CB0, 583, 1),
    (0x1CB1, 584, 1),
    (0x1CB2, 585, 1),
    (0x1CB3, 586, 1),
    (0x1CB4, 587, 1),
    (0x1CB5, 588, 1),
    (0x1CB6, 589, 1),
    (0x1CB7, 590, 1),
    (0x1CB8, 591, 1),
    (0x1CB9, 592, 1),
    (0x1CBA, 593, 1),
    (0x1CBD, 594, 1),
    (0x1CBE, 595, 1),
    (0x1CBF, 596, 1),
    (0x1E00, 597, 1),
    (0x1E02, 598, 1),
    (0x1E04, 599, 1),
    (0x1E06, 600, 1),
    (0x1E08, 601, 1),
    (0x1E0A, 602, 1),
    (0x1E0C, 603, 1),
    (0x1E0E, 604, 1),
    (0x1E10, 605, 1),
    (0x1E12, 606, 1),
    (0x1E14, 607, 1),
    (0x1E16, 608, 1),
    (0x1E18, 609, 1),
    (0x1E1A, 610, 1),
    (0x1E1C, 611, 1),
    (0x1E1E, 612, 1),
    (0x1E20, 613, 1),
    (0x1E22, 614, 1),
    (0x1E24, 615, 1),
    (0x1E26, 616, 1),
    (0x1E28, 617, 1),
    (0x1E2A, 618, 1),
    (0x1E2C, 619, 1),
    (0x1E2E, 620, 1),
    (0x1E30, 621, 1),
    (0x1E32, 622, 1),
    (0x1E34, 623, 1),
    (0x1E36, 624, 1),
    (0x1E38, 625, 1),
    (0x1E3A, 626, 1),
    (0x1E3C, 627, 1),
    (0x1E3E, 628, 1),
    (0x1E40, 629, 1),
    (0x1E42, 630, 1),
    (0x1E44, 631, 1),
    (0x1E46, 632, 1),
    (0x1E48, 633, 1),
    (0x1E4A, 634, 1),
    (0x1E4C, 635, 1),
    (0x1E4E, 636, 1),
    (0x1E50, 637, 1),
    (0x1E52, 638, 1),
    (0x1E54, 639, 1),
    (0x1E56, 640, 1),
    (0x1E58, 641, 1),
    (0x1E5A, 642, 1),
    (0x1E5C, 643, 1),
    (0x1E5E, 644, 1),
    (0x1E60, 645, 1),
    (0x1E62, 646, 1),
    (0x1E64, 647, 1),
    (0x1E66, 648, 1),
    (0x1E68, 649, 1),
    (0x1E6A, 650, 1),
    (0x1E6C, 651, 1),
    (0x1E6E, 652, 1),
    (0x1E70, 653, 1),
    (0x1E72, 654, 1),
    (0x1E74, 655, 1),
    (0x1E76, 656, 1),
    (0x1E78, 657, 1),
    (0x1E7A, 658, 1),
    (0x1E7C, 659, 1),
    (0x1E7E, 660, 1),
    (0x1E80, 661, 1),
    (0x1E82, 662, 1),
    (0x1E84, 663, 1),
    (0x1E86, 664, 1),
    (0x1E88, 665, 1),
    (0x1E8A, 666, 1),
    (0x1E8C, 667, 1),
    (0x1E8E, 668, 1),
    (0x1E90, 669, 1),
    (0x1E92, 670, 1),
    (0x1E94, 671, 1),
    (0x1E96, 672, 2),
    (0x1E97, 674, 2),
    (0x1E98, 676, 2),
    (0x1E99, 678, 2),
    (0x1E9A, 680, 2),
    (0x1E9B, 682, 1),
    (0x1E9E, 683, 2),
    (0x1EA0, 685, 1),
    (0x1EA2, 686, 1),
    (0x1EA4, 687, 1),
    (0x1EA6, 688, 1),
    (0x1EA8, 689, 1),
    (0x1EAA, 690, 1),
    (0x1EAC, 691, 1),
    (0x1EAE, 692, 1),
    (0x1EB0, 693, 1),
    (0x1EB2, 694, 1),
    (0x1EB4, 695, 1),
    (0x1EB6, 696, 1),
    (0x1EB8, 697, 1),
    (0x1EBA, 698, 1),
    (0x1EBC, 699, 1),
    (0x1EBE, 700, 1),
    (0x1EC0, 701, 1),
    (0x1EC2, 702, 1),
    (0x1EC4, 703, 1),
    (0x1EC6, 704, 1),
    (0x1EC8, 705, 1),
    (0x1ECA, 706, 1),
    (0x1ECC, 707, 1),
    (0x1ECE, 708, 1),
    (0x1ED0, 709, 1),
    (0x1ED2, 710, 1),
    (0x1ED4, 711, 1),
    (0x1ED6, 712, 1),
    (0x1ED8, 713, 1),
    (0x1EDA, 714, 1),
    (0x1EDC, 715, 1),
    (0x1EDE, 716, 1),
    (0x1EE0, 717, 1),
    (0x1EE2, 718, 1),
    (0x1EE4, 719, 1),
    (0x1EE6, 720, 1),
    (0x1EE8, 721, 1),
    (0x1EEA, 722, 1),
    (0x1EEC, 723, 1),
    (0x1EEE, 724, 1),
    (0x1EF0, 725, 1),
    (0x1EF2, 726, 1),
    (0x1EF4, 727, 1),
    (0x1EF6, 728, 1),
    (0x1EF8, 729, 1),
    (0x1EFA, 730, 1),
    (0x1EFC, 731, 1),
    (0x1EFE, 732, 1),
    (0x1F08, 733, 1),
    (0x1F09, 734, 1),
    (0x1F0A, 735, 1),
    (0x1F0B, 736, 1),
    (0x1F0C, 737, 1),
    (0x1F0D, 738, 1),
    (0x1F0E, 739, 1),
    (0x1F0F, 740, 1),
    (0x1F18, 741, 1),
    (0x1F19, 742, 1),
    (0x1F1A, 743, 1),
    (0x1F1B, 744, 1),
    (0x1F1C, 745, 1),
    (0x1F1D, 746, 1),
    (0x1F28, 747, 1),
    (0x1F29, 748, 1),
    (0x1F2A, 749, 1),
    (0x1F2B, 750, 1),
    (0x1F2C, 751, 1),
    (0x1F2D, 752, 1),
    (0x1F2E, 753, 1),
    (0x1F2F, 754, 1),
    (0x1F38, 755, 1),
    (0x1F39, 756, 1),
    (0x1F3A, 757, 1),
    (0x1F3B, 758, 1),
    (0x1F3C, 759, 1),
    (0x1F3D, 760, 1),
    (0x1F3E, 761, 1),
    (0x1F3F, 762, 1),
    (0x1F48, 763, 1),
    (0x1F49, 764, 1),
    (0x1F4A, 765, 1),
    (0x1F4B, 766, 1),
    (0x1F4C, 767, 1),
    (0x1F4D, 768, 1),
    (0x1F50, 769, 2),
    (0x1F52, 771, 3),
    (0x1F54, 774, 3),
    (0x1F56, 777, 3),
    (0x1F59, 780, 1),
    (0x1F5B, 781, 1),
    (0x1F5D, 782, 1),
    (0x1F5F, 783, 1),
    (0x1F68, 784, 1),
    (0x1F69, 785, 1),
    (0x1F6A, 786, 1),
    (0x1F6B, 787, 1),
    (0x1F6C, 788, 1),
    (0x1F6D, 789, 1),
    (0x1F6E, 790, 1),
    (0x1F6F, 791, 1),
    (0x1F80, 792, 2),
    (0x1F81, 794, 2),
    (0x1F82, 796, 2),
    (0x1F83, 798, 2),
    (0x1F84, 800, 2),
    (0x1F85, 802, 2),
    (0x1F86, 804, 2),
    (0x1F87, 806, 2),
    (0x1F88, 808, 2),
    (0x1F89, 810, 2),
    (0x1F8A, 812, 2),
    (0x1F8B, 814, 2),
    (0x1F8C, 816, 2),
    (0x1F8D, 818, 2),
    (0x1F8E, 820, 2),
    (0x1F8F, 822, 2),
    (0x1F90, 824, 2),
    (0x1F91, 826, 2),
    (0x1F92, 828, 2),
    (0x1F93, 830, 2),
    (0x1F94, 832, 2),
    (0x1F95, 834, 2),
    (0x1F96, 836, 2),
    (0x1F97, 838, 2),
    (0x1F98, 840, 2),
    (0x1F99, 842, 2),
    (0x1F9A, 844, 2),
    (0x1F9B, 846, 2),
    (0x1F9C, 848, 2),
    (0x1F9D, 850, 2),
    (0x1F9E, 852, 2),
    (0x1F9F, 854, 2),
    (0x1FA0, 856, 2),
    (0x1FA1, 858, 2),
    (0x1FA2, 860, 2),
    (0x1FA3, 862, 2),
    (0x1FA4, 864, 2),
    (0x1FA5, 866, 2),
    (0x1FA6, 868, 2),
    (0x1FA7, 870, 2),
    (0x1FA8, 872, 2),
    (0x1FA9, 874, 2),
    (0x1FAA, 876, 2),
    (0x1FAB, 878, 2),
    (0x1FAC, 880, 2),
    (0x1FAD, 882, 2),
    (0x1FAE, 884, 2),
    (0x1FAF, 886, 2),
    (0x1FB2, 888, 2),
    (0x1FB3, 890, 2),
    (0x1FB4, 892, 2),
    (0x1FB6, 894, 2),
    (0x1FB7, 896, 3),
    (0x1FB8, 899, 1),
    (0x1FB9, 900, 1),
    (0x1FBA, 901, 1),
    (0x1FBB, 902, 1),
    (0x1FBC, 903, 2),
    (0x1FBE, 905, 1),
    (0x1FC2, 906, 2),
    (0x1FC3, 908, 2),
    (0x1FC4, 910, 2),
    (0x1FC6, 912, 2),
    (0x1FC7, 914, 3),
    (0x1FC8, 917, 1),
    (0x1FC9, 918, 1),
    (0x1FCA, 919, 1),
    (0x1FCB, 920, 1),
    (0x1FCC, 921, 2),
    (0x1FD2, 923, 3),
    (0x1FD3, 926, 3),
    (0x1FD6, 929, 2),
    (0x1FD7, 931, 3),
    (0x1FD8, 934, 1),
    (0x1FD9, 935, 1),
    (0x1FDA, 936, 1),
    (0x1FDB, 937, 1),
    (0x1FE2, 938, 3),
    (0x1FE3, 941, 3),
    (0x1FE4, 944, 2),
    (0x1FE6, 946, 2),
    (0x1FE7, 948, 3),
    (0x1FE8, 951, 1),
    (0x1FE9, 952, 1),
    (0x1FEA, 953, 1),
    (0x1FEB, 954, 1),
    (0x1FEC, 955, 1),
    (0x1FF2, 956, 2),
    (0x1FF3, 958, 2),
    (0x1FF4, 960, 2),
    (0x1FF6, 962, 2),
    (0x1FF7, 964, 3),
    (0x1FF8, 967, 1),
    (0x1FF9, 968, 1),
    (0x1FFA, 969, 1),
    (0x1FFB, 970, 1),
    (0x1FFC, 971, 2),
    (0x2126, 973, 1),
    (0x212A, 974, 1),
    (0x212B, 975, 1),
    (0x2132, 976, 1),
    (0x2160, 977, 1),
    (0x2161, 978, 1),
    (0x2162, 979, 1),
    (0x2163, 980, 1),
    (0x2164, 981, 1),
    (0x2165, 982, 1),
    (0x2166, 983, 1),
    (0x2167, 984, 1),
    (0x2168, 985, 1),
    (0x2169, 986, 1),
    (0x216A, 987, 1),
    (0x216B, 988, 1),
    (0x216C, 989, 1),
    (0x216D, 990, 1),
    (0x216E, 991, 1),
    (0x216F, 992, 1),
    (0x2183, 993, 1),
    (0x24B6, 994, 1),
    (0x24B7, 995, 1),
    (0x24B8, 996, 1),
    (0x24B9, 997, 1),
    (0x24BA, 998, 1),
    (0x24BB, 999, 1),
    (0x24BC, 1000, 1),
    (0x24BD, 1001, 1),
    (0x24BE, 1002, 1),
    (0x24BF, 1003, 1),
    (0x24C0, 1004, 1),
    (0x24C1, 1005, 1),
    (0x24C2, 1006, 1),
    (0x24C3, 1007, 1),
    (0x24C4, 1008, 1),
    (0x24C5, 1009, 1),
    (0x24C6, 1010, 1),
    (0x24C7, 1011, 1),
    (0x24C8, 1012, 1),
    (0x24C9, 1013, 1),
    (0x24CA, 1014, 1),
    (0x24CB, 1015, 1),
    (0x24CC, 1016, 1),
    (0x24CD, 1017, 1),
    (0x24CE, 1018, 1),
    (0x24CF, 1019, 1),
    (0x2C00, 1020, 1),
    (0x2C01, 1021, 1),
    (0x2C02, 1022, 1),
    (0x2C03, 1023, 1),
    (0x2C04, 1024, 1),
    (0x2C05, 1025, 1),
    (0x2C06, 1026, 1),
    (0x2C07, 1027, 1),
    (0x2C08, 1028, 1),
    (0x2C09, 1029, 1),
    (0x2C0A, 1030, 1),
    (0x2C0B, 1031, 1),
    (0x2C0C, 1032, 1),
    (0x2C0D, 1033, 1),
    (0x2C0E, 1034, 1),
    (0x2C0F, 1035, 1),
    (0x2C10, 1036, 1),
    (0x2C11, 1037, 1),
    (0x2C12, 1038, 1),
    (0x2C13, 1039, 1),
    (0x2C14, 1040, 1),
    (0x2C15, 1041, 1),
    (0x2C16, 1042, 1),
    (0x2C17, 1043, 1),
    (0x2C18, 1044, 1),
    (0x2C19, 1045, 1),
    (0x2C1A, 1046, 1),
    (0x2C1B, 1047, 1),
    (0x2C1C, 1048, 1),
    (0x2C1D, 1049, 1),
    (0x2C1E, 1050, 1),
    (0x2C1F, 1051, 1),
    (0x2C20, 1052, 1),
    (0x2C21, 1053, 1),
    (0x2C22, 1054, 1),
    (0x2C23, 1055, 1),
    (0x2C24, 1056, 1),
    (0x2C25, 1057, 1),
    (0x2C26, 1058, 1),
    (0x2C27, 1059, 1),
    (0x2C28, 1060, 1),
    (0x2C29, 1061, 1),
    (0x2C2A, 1062, 1),
    (0x2C2B, 1063, 1),
    (0x2C2C, 1064, 1),
    (0x2C2D, 1065, 1),
    (0x2C2E, 1066, 1),
    (0x2C2F, 1067, 1),
    (0x2C60, 1068, 1),
    (0x2C62, 1069, 1),
    (0x2C63, 1070, 1),
    (0x2C64, 1071, 1),
    (0x2C67, 1072, 1),
    (0x2C69, 1073, 1),
    (0x2C6B, 1074, 1),
    (0x2C6D, 1075, 1),
    (0x2C6E, 1076, 1),
    (0x2C6F, 1077, 1),
    (0x2C70, 1078, 1),
    (0x2C72, 1079, 1),
    (0x2C75, 1080, 1),
    (0x2C7E, 1081, 1),
    (0x2C7F, 1082, 1),
    (0x2C80, 1083, 1),
    (0x2C82, 1084, 1),
    (0x2C84, 1085, 1),
    (0x2C86, 1086, 1),
    (0x2C88, 1087, 1),
    (0x2C8A, 1088, 1),
    (0x2C8C, 1089, 1),
    (0x2C8E, 1090, 1),
    (0x2C90, 1091, 1),
    (0x2C92, 1092, 1),
    (0x2C94, 1093, 1),
    (0x2C96, 1094, 1),
    (0x2C98, 1095, 1),
    (0x2C9A, 1096, 1),
    (0x2C9C, 1097, 1),
    (0x2C9E, 1098, 1),
    (0x2CA0, 1099, 1),
    (0x2CA2, 1100, 1),
    (0x2CA4, 1101, 1),
    (0x2CA6, 1102, 1),
    (0x2CA8, 1103, 1),
    (0x2CAA, 1104, 1),
    (0x2CAC, 1105, 1),
    (0x2CAE, 1106, 1),
    (0x2CB0, 1107, 1),
    (0x2CB2, 1108, 1),
    (0x2CB4, 1109, 1),
    (0x2CB6, 1110, 1),
    (0x2CB8, 1111, 1),
    (0x2CBA, 1112, 1),
    (0x2CBC, 1113, 1),
    (0x2CBE, 1114, 1),
    (0x2CC0, 1115, 1),
    (0x2CC2, 1116, 1),
    (0x2CC4, 1117, 1),
    (0x2CC6, 1118, 1),
    (0x2CC8, 1119, 1),
    (0x2CCA, 1120, 1),
    (0x2CCC, 1121, 1),
    (0x2CCE, 1122, 1),
    (0x2CD0, 1123, 1),
    (0x2CD2, 1124, 1),
    (0x2CD4, 1125, 1),
    (0x2CD6, 1126, 1),
    (0x2CD8, 1127, 1),
    (0x2CDA, 1128, 1),
    (0x2CDC, 1129, 1),
    (0x2CDE, 1130, 1),
    (0x2CE0, 1131, 1),
    (0x2CE2, 1132, 1),
    (0x2CEB, 1133, 1),
    (0x2CED, 1134, 1),
    (0x2CF2, 1135, 1),
    (0xA640, 1136, 1),
    (0xA642, 1137, 1),
    (0xA644, 1138, 1),
    (0xA646, 1139, 1),
    (0xA648, 1140, 1),
    (0xA64A, 1141, 1),
    (0xA64C, 1142, 1),
    (0xA64E, 1143, 1),
    (0xA650, 1144, 1),
    (0xA652, 1145, 1),
    (0xA654, 1146, 1),
    (0xA656, 1147, 1),
    (0xA658, 1148, 1),
    (0xA65A, 1149, 1),
    (0xA65C, 1150, 1),
    (0xA65E, 1151, 1),
    (0xA660, 1152, 1),
    (0xA662, 1153, 1),
    (0xA664, 1154, 1),
    (0xA666, 1155, 1),
    (0xA668, 1156, 1),
    (0xA66A, 1157, 1),
    (0xA66C, 1158, 1),
    (0xA680, 1159, 1),
    (0xA682, 1160, 1),
    (0xA684, 1161, 1),
    (0xA686, 1162, 1),
    (0xA688, 1163, 1),
    (0xA68A, 1164, 1),
    (0xA68C, 1165, 1),
    (0xA68E, 1166, 1),
    (0xA690, 1167, 1),
    (0xA692, 1168, 1),
    (0xA694, 1169, 1),
    (0xA696, 1170, 1),
    (0xA698, 1171, 1),
    (0xA69A, 1172, 1),
    (0xA722, 1173, 1),
    (0xA724, 1174, 1),
    (0xA726, 1175, 1),
    (0xA728, 1176, 1),
    (0xA72A, 1177, 1),
    (0xA72C, 1178, 1),
    (0xA72E, 1179, 1),
    (0xA732, 1180, 1),
    (0xA734, 1181, 1),
    (0xA736, 1182, 1),
    (0xA738, 1183, 1),
    (0xA73A, 1184, 1),
    (0xA73C, 1185, 1),
    (0xA73E, 1186, 1),
    (0xA740, 1187, 1),
    (0xA742, 1188, 1),
    (0xA744, 1189, 1),
    (0xA746, 1190, 1),
    (0xA748, 1191, 1),
    (0xA74A, 1192, 1),
    (0xA74C, 1193, 1),
    (0xA74E, 1194, 1),
    (0xA750, 1195, 1),
    (0xA752, 1196, 1),
    (0xA754, 1197, 1),
    (0xA756, 1198, 1),
    (0xA758, 1199, 1),
    (0xA75A, 1200, 1),
    (0xA75C, 1201, 1),
    (0xA75E, 1202, 1),
    (0xA760, 1203, 1),
    (0xA762, 1204, 1),
    (0xA764, 1205, 1),
    (0xA766, 1206, 1),
    (0xA768, 1207, 1),
    (0xA76A, 1208, 1),
    (0xA76C, 1209, 1),
    (0xA76E, 1210, 1),
    (0xA779, 1211, 1),
    (0xA77B, 1212, 1),
    (0xA77D, 1213, 1),
    (0xA77E, 1214, 1),
    (0xA780, 1215, 1),
    (0xA782, 1216, 1),
    (0xA784, 1217, 1),
    (0xA786, 1218, 1),
    (0xA78B, 1219, 1),
    (0xA78D, 1220, 1),
    (0xA790, 1221, 1),
    (0xA792, 1222, 1),
    (0xA796, 1223, 1),
    (0xA798, 1224, 1),
    (0xA79A, 1225, 1),
    (0xA79C, 1226, 1),
    (0xA79E, 1227, 1),
    (0xA7A0, 1228, 1),
    (0xA7A2, 1229, 1),
    (0xA7A4, 1230, 1),
    (0xA7A6, 1231, 1),
    (0xA7A8, 1232, 1),
    (0xA7AA, 1233, 1),
    (0xA7AB, 1234, 1),
    (0xA7AC, 1235, 1),
    (0xA7AD, 1236, 1),
    (0xA7AE, 1237, 1),
    (0xA7B0, 1238, 1),
    (0xA7B1, 1239, 1),
    (0xA7B2, 1240, 1),
    (0xA7B3, 1241, 1),
    (0xA7B4, 1242, 1),
    (0xA7B6, 1243, 1),
    (0xA7B8, 1244, 1),
    (0xA7BA, 1245, 1),
    (0xA7BC, 1246, 1),
    (0xA7BE, 1247, 1),
    (0xA7C0, 1248, 1),
    (0xA7C2, 1249, 1),
    (0xA7C4, 1250, 1),
    (0xA7C5, 1251, 1),
    (0xA7C6, 1252, 1),
    (0xA7C7, 1253, 1),
    (0xA7C9, 1254, 1),
    (0xA7CB, 1255, 1),
    (0xA7CC, 1256, 1),
    (0xA7CE, 1257, 1),
    (0xA7D0, 1258, 1),
    (0xA7D2, 1259, 1),
    (0xA7D4, 1260, 1),
    (0xA7D6, 1261, 1),
    (0xA7D8, 1262, 1),
    (0xA7DA, 1263, 1),
    (0xA7DC, 1264, 1),
    (0xA7DD, 1265, 1),
    (0xA7E2, 1266, 1),
    (0xA7F5, 1267, 1),
    (0xAB6C, 1268, 1),
    (0xAB6D, 1269, 1),
    (0xAB70, 1270, 1),
    (0xAB71, 1271, 1),
    (0xAB72, 1272, 1),
    (0xAB73, 1273, 1),
    (0xAB74, 1274, 1),
    (0xAB75, 1275, 1),
    (0xAB76, 1276, 1),
    (0xAB77, 1277, 1),
    (0xAB78, 1278, 1),
    (0xAB79, 1279, 1),
    (0xAB7A, 1280, 1),
    (0xAB7B, 1281, 1),
    (0xAB7C, 1282, 1),
    (0xAB7D, 1283, 1),
    (0xAB7E, 1284, 1),
    (0xAB7F, 1285, 1),
    (0xAB80, 1286, 1),
    (0xAB81, 1287, 1),
    (0xAB82, 1288, 1),
    (0xAB83, 1289, 1),
    (0xAB84, 1290, 1),
    (0xAB85, 1291, 1),
    (0xAB86, 1292, 1),
    (0xAB87, 1293, 1),
    (0xAB88, 1294, 1),
    (0xAB89, 1295, 1),
    (0xAB8A, 1296, 1),
    (0xAB8B, 1297, 1),
    (0xAB8C, 1298, 1),
    (0xAB8D, 1299, 1),
    (0xAB8E, 1300, 1),
    (0xAB8F, 1301, 1),
    (0xAB90, 1302, 1),
    (0xAB91, 1303, 1),
    (0xAB92, 1304, 1),
    (0xAB93, 1305, 1),
    (0xAB94, 1306, 1),
    (0xAB95, 1307, 1),
    (0xAB96, 1308, 1),
    (0xAB97, 1309, 1),
    (0xAB98, 1310, 1),
    (0xAB99, 1311, 1),
    (0xAB9A, 1312, 1),
    (0xAB9B, 1313, 1),
    (0xAB9C, 1314, 1),
    (0xAB9D, 1315, 1),
    (0xAB9E, 1316, 1),
    (0xAB9F, 1317, 1),
    (0xABA0, 1318, 1),
    (0xABA1, 1319, 1),
    (0xABA2, 1320, 1),
    (0xABA3, 1321, 1),
    (0xABA4, 1322, 1),
    (0xABA5, 1323, 1),
    (0xABA6, 1324, 1),
    (0xABA7, 1325, 1),
    (0xABA8, 1326, 1),
    (0xABA9, 1327, 1),
    (0xABAA, 1328, 1),
    (0xABAB, 1329, 1),
    (0xABAC, 1330, 1),
    (0xABAD, 1331, 1),
    (0xABAE, 1332, 1),
    (0xABAF, 1333, 1),
    (0xABB0, 1334, 1),
    (0xABB1, 1335, 1),
    (0xABB2, 1336, 1),
    (0xABB3, 1337, 1),
    (0xABB4, 1338, 1),
    (0xABB5, 1339, 1),
    (0xABB6, 1340, 1),
    (0xABB7, 1341, 1),
    (0xABB8, 1342, 1),
    (0xABB9, 1343, 1),
    (0xABBA, 1344, 1),
    (0xABBB, 1345, 1),
    (0xABBC, 1346, 1),
    (0xABBD, 1347, 1),
    (0xABBE, 1348, 1),
    (0xABBF, 1349, 1),
    (0xFB00, 1350, 2),
    (0xFB01, 1352, 2),
    (0xFB02, 1354, 2),
    (0xFB03, 1356, 3),
    (0xFB04, 1359, 3),
    (0xFB05, 1362, 2),
    (0xFB06, 1364, 2),
    (0xFB13, 1366, 2),
    (0xFB14, 1368, 2),
    (0xFB15, 1370, 2),
    (0xFB16, 1372, 2),
    (0xFB17, 1374, 2),
    (0xFF21, 1376, 1),
    (0xFF22, 1377, 1),
    (0xFF23, 1378, 1),
    (0xFF24, 1379, 1),
    (0xFF25, 1380, 1),
    (0xFF26, 1381, 1),
    (0xFF27, 1382, 1),
    (0xFF28, 1383, 1),
    (0xFF29, 1384, 1),
    (0xFF2A, 1385, 1),
    (0xFF2B, 1386, 1),
    (0xFF2C, 1387, 1),
    (0xFF2D, 1388, 1),
    (0xFF2E, 1389, 1),
    (0xFF2F, 1390, 1),
    (0xFF30, 1391, 1),
    (0xFF31, 1392, 1),
    (0xFF32, 1393, 1),
    (0xFF33, 1394, 1),
    (0xFF34, 1395, 1),
    (0xFF35, 1396, 1),
    (0xFF36, 1397, 1),
    (0xFF37, 1398, 1),
    (0xFF38, 1399, 1),
    (0xFF39, 1400, 1),
    (0xFF3A, 1401, 1),
    (0x10400, 1402, 1),
    (0x10401, 1403, 1),
    (0x10402, 1404, 1),
    (0x10403, 1405, 1),
    (0x10404, 1406, 1),
    (0x10405, 1407, 1),
    (0x10406, 1408, 1),
    (0x10407, 1409, 1),
    (0x10408, 1410, 1),
    (0x10409, 1411, 1),
    (0x1040A, 1412, 1),
    (0x1040B, 1413, 1),
    (0x1040C, 1414, 1),
    (0x1040D, 1415, 1),
    (0x1040E, 1416, 1),
    (0x1040F, 1417, 1),
    (0x10410, 1418, 1),
    (0x10411, 1419, 1),
    (0x10412, 1420, 1),
    (0x10413, 1421, 1),
    (0x10414, 1422, 1),
    (0x10415, 1423, 1),
    (0x10416, 1424, 1),
    (0x10417, 1425, 1),
    (0x10418, 1426, 1),
    (0x10419, 1427, 1),
    (0x1041A, 1428, 1),
    (0x1041B, 1429, 1),
    (0x1041C, 1430, 1),
    (0x1041D, 1431, 1),
    (0x1041E, 1432, 1),
    (0x1041F, 1433, 1),
    (0x10420, 1434, 1),
    (0x10421, 1435, 1),
    (0x10422, 1436, 1),
    (0x10423, 1437, 1),
    (0x10424, 1438, 1),
    (0x10425, 1439, 1),
    (0x10426, 1440, 1),
    (0x10427, 1441, 1),
    (0x104B0, 1442, 1),
    (0x104B1, 1443, 1),
    (0x104B2, 1444, 1),
    (0x104B3, 1445, 1),
    (0x104B4, 1446, 1),
    (0x104B5, 1447, 1),
    (0x104B6, 1448, 1),
    (0x104B7, 1449, 1),
    (0x104B8, 1450, 1),
    (0x104B9, 1451, 1),
    (0x104BA, 1452, 1),
    (0x104BB, 1453, 1),
    (0x104BC, 1454, 1),
    (0x104BD, 1455, 1),
    (0x104BE, 1456, 1),
    (0x104BF, 1457, 1),
    (0x104C0, 1458, 1),
    (0x104C1, 1459, 1),
    (0x104C2, 1460, 1),
    (0x104C3, 1461, 1),
    (0x104C4, 1462, 1),
    (0x104C5, 1463, 1),
    (0x104C6, 1464, 1),
    (0x104C7, 1465, 1),
    (0x104C8, 1466, 1),
    (0x104C9, 1467, 1),
    (0x104CA, 1468, 1),
    (0x104CB, 1469, 1),
    (0x104CC, 1470, 1),
    (0x104CD, 1471, 1),
    (0x104CE, 1472, 1),
    (0x104CF, 1473, 1),
    (0x104D0, 1474, 1),
    (0x104D1, 1475, 1),
    (0x104D2, 1476, 1),
    (0x104D3, 1477, 1),
    (0x10570, 1478, 1),
    (0x10571, 1479, 1),
    (0x10572, 1480, 1),
    (0x10573, 1481, 1),
    (0x10574, 1482, 1),
    (0x10575, 1483, 1),
    (0x10576, 1484, 1),
    (0x10577, 1485, 1),
    (0x10578, 1486, 1),
    (0x10579, 1487, 1),
    (0x1057A, 1488, 1),
    (0x1057C, 1489, 1),
    (0x1057D, 1490, 1),
    (0x1057E, 1491, 1),
    (0x1057F, 1492, 1),
    (0x10580, 1493, 1),
    (0x10581, 1494, 1),
    (0x10582, 1495, 1),
    (0x10583, 1496, 1),
    (0x10584, 1497, 1),
    (0x10585, 1498, 1),
    (0x10586, 1499, 1),
    (0x10587, 1500, 1),
    (0x10588, 1501, 1),
    (0x10589, 1502, 1),
    (0x1058A, 1503, 1),
    (0x1058C, 1504, 1),
    (0x1058D, 1505, 1),
    (0x1058E, 1506, 1),
    (0x1058F, 1507, 1),
    (0x10590, 1508, 1),
    (0x10591, 1509, 1),
    (0x10592, 1510, 1),
    (0x10594, 1511, 1),
    (0x10595, 1512, 1),
    (0x10C80, 1513, 1),
    (0x10C81, 1514, 1),
    (0x10C82, 1515, 1),
    (0x10C83, 1516, 1),
    (0x10C84, 1517, 1),
    (0x10C85, 1518, 1),
    (0x10C86, 1519, 1),
    (0x10C87, 1520, 1),
    (0x10C88, 1521, 1),
    (0x10C89, 1522, 1),
    (0x10C8A, 1523, 1),
    (0x10C8B, 1524, 1),
    (0x10C8C, 1525, 1),
    (0x10C8D, 1526, 1),
    (0x10C8E, 1527, 1),
    (0x10C8F, 1528, 1),
    (0x10C90, 1529, 1),
    (0x10C91, 1530, 1),
    (0x10C92, 1531, 1),
    (0x10C93, 1532, 1),
    (0x10C94, 1533, 1),
    (0x10C95, 1534, 1),
    (0x10C96, 1535, 1),
    (0x10C97, 1536, 1),
    (0x10C98, 1537, 1),
    (0x10C99, 1538, 1),
    (0x10C9A, 1539, 1),
    (0x10C9B, 1540, 1),
    (0x10C9C, 1541, 1),
    (0x10C9D, 1542, 1),
    (0x10C9E, 1543, 1),
    (0x10C9F, 1544, 1),
    (0x10CA0, 1545, 1),
    (0x10CA1, 1546, 1),
    (0x10CA2, 1547, 1),
    (0x10CA3, 1548, 1),
    (0x10CA4, 1549, 1),
    (0x10CA5, 1550, 1),
    (0x10CA6, 1551, 1),
    (0x10CA7, 1552, 1),
    (0x10CA8, 1553, 1),
    (0x10CA9, 1554, 1),
    (0x10CAA, 1555, 1),
    (0x10CAB, 1556, 1),
    (0x10CAC, 1557, 1),
    (0x10CAD, 1558, 1),
    (0x10CAE, 1559, 1),
    (0x10CAF, 1560, 1),
    (0x10CB0, 1561, 1),
    (0x10CB1, 1562, 1),
    (0x10CB2, 1563, 1),
    (0x10D50, 1564, 1),
    (0x10D51, 1565, 1),
    (0x10D52, 1566, 1),
    (0x10D53, 1567, 1),
    (0x10D54, 1568, 1),
    (0x10D55, 1569, 1),
    (0x10D56, 1570, 1),
    (0x10D57, 1571, 1),
    (0x10D58, 1572, 1),
    (0x10D59, 1573, 1),
    (0x10D5A, 1574, 1),
    (0x10D5B, 1575, 1),
    (0x10D5C, 1576, 1),
    (0x10D5D, 1577, 1),
    (0x10D5E, 1578, 1),
    (0x10D5F, 1579, 1),
    (0x10D60, 1580, 1),
    (0x10D61, 1581, 1),
    (0x10D62, 1582, 1),
    (0x10D63, 1583, 1),
    (0x10D64, 1584, 1),
    (0x10D65, 1585, 1),
    (0x118A0, 1586, 1),
    (0x118A1, 1587, 1),
    (0x118A2, 1588, 1),
    (0x118A3, 1589, 1),
    (0x118A4, 1590, 1),
    (0x118A5, 1591, 1),
    (0x118A6, 1592, 1),
    (0x118A7, 1593, 1),
    (0x118A8, 1594, 1),
    (0x118A9, 1595, 1),
    (0x118AA, 1596, 1),
    (0x118AB, 1597, 1),
    (0x118AC, 1598, 1),
    (0x118AD, 1599, 1),
    (0x118AE, 1600, 1),
    (0x118AF, 1601, 1),
    (0x118B0, 1602, 1),
    (0x118B1, 1603, 1),
    (0x118B2, 1604, 1),
    (0x118B3, 1605, 1),
    (0x118B4, 1606, 1),
    (0x118B5, 1607, 1),
    (0x118B6, 1608, 1),
    (0x118B7, 1609, 1),
    (0x118B8, 1610, 1),
    (0x118B9, 1611, 1),
    (0x118BA, 1612, 1),
    (0x118BB, 1613, 1),
    (0x118BC, 1614, 1),
    (0x118BD, 1615, 1),
    (0x118BE, 1616, 1),
    (0x118BF, 1617, 1),
    (0x16E40, 1618, 1),
    (0x16E41, 1619, 1),
    (0x16E42, 1620, 1),
    (0x16E43, 1621, 1),
    (0x16E44, 1622, 1),
    (0x16E45, 1623, 1),
    (0x16E46, 1624, 1),
    (0x16E47, 1625, 1),
    (0x16E48, 1626, 1),
    (0x16E49, 1627, 1),
    (0x16E4A, 1628, 1),
    (0x16E4B, 1629, 1),
    (0x16E4C, 1630, 1),
    (0x16E4D, 1631, 1),
    (0x16E4E, 1632, 1),
    (0x16E4F, 1633, 1),
    (0x16E50, 1634, 1),
    (0x16E51, 1635, 1),
    (0x16E52, 1636, 1),
    (0x16E53, 1637, 1),
    (0x16E54, 1638, 1),
    (0x16E55, 1639, 1),
    (0x16E56, 1640, 1),
    (0x16E57, 1641, 1),
    (0x16E58, 1642, 1),
    (0x16E59, 1643, 1),
    (0x16E5A, 1644, 1),
    (0x16E5B, 1645, 1),
    (0x16E5C, 1646, 1),
    (0x16E5D, 1647, 1),
    (0x16E5E, 1648, 1),
    (0x16E5F, 1649, 1),
    (0x16EA0, 1650, 1),
    (0x16EA1, 1651, 1),
    (0x16EA2, 1652, 1),
    (0x16EA3, 1653, 1),
    (0x16EA4, 1654, 1),
    (0x16EA5, 1655, 1),
    (0x16EA6, 1656, 1),
    (0x16EA7, 1657, 1),
    (0x16EA8, 1658, 1),
    (0x16EA9, 1659, 1),
    (0x16EAA, 1660, 1),
    (0x16EAB, 1661, 1),
    (0x16EAC, 1662, 1),
    (0x16EAD, 1663, 1),
    (0x16EAE, 1664, 1),
    (0x16EAF, 1665, 1),
    (0x16EB0, 1666, 1),
    (0x16EB1, 1667, 1),
    (0x16EB2, 1668, 1),
    (0x16EB3, 1669, 1),
    (0x16EB4, 1670, 1),
    (0x16EB5, 1671, 1),
    (0x16EB6, 1672, 1),
    (0x16EB7, 1673, 1),
    (0x16EB8, 1674, 1),
    (0x1DF40, 1675, 1),
    (0x1DF48, 1676, 1),
    (0x1DF4A, 1677, 1),
    (0x1DF4D, 1678, 1),
    (0x1DF51, 1679, 1),
    (0x1DF68, 1680, 1),
    (0x1DF6A, 1681, 1),
    (0x1DF6C, 1682, 1),
    (0x1DF6E, 1683, 1),
    (0x1DF72, 1684, 1),
    (0x1DF74, 1685, 1),
    (0x1DF76, 1686, 1),
    (0x1DF78, 1687, 1),
    (0x1DF7A, 1688, 1),
    (0x1DF7C, 1689, 1),
    (0x1DF7E, 1690, 1),
    (0x1DF95, 1691, 2),
    (0x1E900, 1693, 1),
    (0x1E901, 1694, 1),
    (0x1E902, 1695, 1),
    (0x1E903, 1696, 1),
    (0x1E904, 1697, 1),
    (0x1E905, 1698, 1),
    (0x1E906, 1699, 1),
    (0x1E907, 1700, 1),
    (0x1E908, 1701, 1),
    (0x1E909, 1702, 1),
    (0x1E90A, 1703, 1),
    (0x1E90B, 1704, 1),
    (0x1E90C, 1705, 1),
    (0x1E90D, 1706, 1),
    (0x1E90E, 1707, 1),
    (0x1E90F, 1708, 1),
    (0x1E910, 1709, 1),
    (0x1E911, 1710, 1),
    (0x1E912, 1711, 1),
    (0x1E913, 1712, 1),
    (0x1E914, 1713, 1),
    (0x1E915, 1714, 1),
    (0x1E916, 1715, 1),
    (0x1E917, 1716, 1),
    (0x1E918, 1717, 1),
    (0x1E919, 1718, 1),
    (0x1E91A, 1719, 1),
    (0x1E91B, 1720, 1),
    (0x1E91C, 1721, 1),
    (0x1E91D, 1722, 1),
    (0x1E91E, 1723, 1),
    (0x1E91F, 1724, 1),
    (0x1E920, 1725, 1),
    (0x1E921, 1726, 1),
];

const CASE_FOLDING_FULL_POOL: &[u32] = &[
    0x0061, 0x0062, 0x0063, 0x0064, 0x0065, 0x0066, 0x0067, 0x0068, 0x0069, 0x006A, 0x006B, 0x006C,
    0x006D, 0x006E, 0x006F, 0x0070, 0x0071, 0x0072, 0x0073, 0x0074, 0x0075, 0x0076, 0x0077, 0x0078,
    0x0079, 0x007A, 0x03BC, 0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8,
    0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED, 0x00EE, 0x00EF, 0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4,
    0x00F5, 0x00F6, 0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x0073, 0x0073, 0x0101,
    0x0103, 0x0105, 0x0107, 0x0109, 0x010B, 0x010D, 0x010F, 0x0111, 0x0113, 0x0115, 0x0117, 0x0119,
    0x011B, 0x011D, 0x011F, 0x0121, 0x0123, 0x0125, 0x0127, 0x0129, 0x012B, 0x012D, 0x012F, 0x0069,
    0x0307, 0x0133, 0x0135, 0x0137, 0x013A, 0x013C, 0x013E, 0x0140, 0x0142, 0x0144, 0x0146, 0x0148,
    0x02BC, 0x006E, 0x014B, 0x014D, 0x014F, 0x0151, 0x0153, 0x0155, 0x0157, 0x0159, 0x015B, 0x015D,
    0x015F, 0x0161, 0x0163, 0x0165, 0x0167, 0x0169, 0x016B, 0x016D, 0x016F, 0x0171, 0x0173, 0x0175,
    0x0177, 0x00FF, 0x017A, 0x017C, 0x017E, 0x0073, 0x0253, 0x0183, 0x0185, 0x0254, 0x0188, 0x0256,
    0x0257, 0x018C, 0x01DD, 0x0259, 0x025B, 0x0192, 0x0260, 0x0263, 0x0269, 0x0268, 0x0199, 0x026F,
    0x0272, 0x0275, 0x01A1, 0x01A3, 0x01A5, 0x0280, 0x01A8, 0x0283, 0x01AD, 0x0288, 0x01B0, 0x028A,
    0x028B, 0x01B4, 0x01B6, 0x0292, 0x01B9, 0x01BD, 0x01C6, 0x01C6, 0x01C9, 0x01C9, 0x01CC, 0x01CC,
    0x01CE, 0x01D0, 0x01D2, 0x01D4, 0x01D6, 0x01D8, 0x01DA, 0x01DC, 0x01DF, 0x01E1, 0x01E3, 0x01E5,
    0x01E7, 0x01E9, 0x01EB, 0x01ED, 0x01EF, 0x006A, 0x030C, 0x01F3, 0x01F3, 0x01F5, 0x0195, 0x01BF,
    0x01F9, 0x01FB, 0x01FD, 0x01FF, 0x0201, 0x0203, 0x0205, 0x0207, 0x0209, 0x020B, 0x020D, 0x020F,
    0x0211, 0x0213, 0x0215, 0x0217, 0x0219, 0x021B, 0x021D, 0x021F, 0x019E, 0x0223, 0x0225, 0x0227,
    0x0229, 0x022B, 0x022D, 0x022F, 0x0231, 0x0233, 0x2C65, 0x023C, 0x019A, 0x2C66, 0x0242, 0x0180,
    0x0289, 0x028C, 0x0247, 0x0249, 0x024B, 0x024D, 0x024F, 0x03B9, 0x0371, 0x0373, 0x0377, 0x03F3,
    0x03AC, 0x03AD, 0x03AE, 0x03AF, 0x03CC, 0x03CD, 0x03CE, 0x03B9, 0x0308, 0x0301, 0x03B1, 0x03B2,
    0x03B3, 0x03B4, 0x03B5, 0x03B6, 0x03B7, 0x03B8, 0x03B9, 0x03BA, 0x03BB, 0x03BC, 0x03BD, 0x03BE,
    0x03BF, 0x03C0, 0x03C1, 0x03C3, 0x03C4, 0x03C5, 0x03C6, 0x03C7, 0x03C8, 0x03C9, 0x03CA, 0x03CB,
    0x03C5, 0x0308, 0x0301, 0x03C3, 0x03D7, 0x03B2, 0x03B8, 0x03C6, 0x03C0, 0x03D9, 0x03DB, 0x03DD,
    0x03DF, 0x03E1, 0x03E3, 0x03E5, 0x03E7, 0x03E9, 0x03EB, 0x03ED, 0x03EF, 0x03BA, 0x03C1, 0x03B8,
    0x03B5, 0x03F8, 0x03F2, 0x03FB, 0x037B, 0x037C, 0x037D, 0x0450, 0x0451, 0x0452, 0x0453, 0x0454,
    0x0455, 0x0456, 0x0457, 0x0458, 0x0459, 0x045A, 0x045B, 0x045C, 0x045D, 0x045E, 0x045F, 0x0430,
    0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C,
    0x043D, 0x043E, 0x043F, 0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447, 0x0448,
    0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F, 0x0461, 0x0463, 0x0465, 0x0467, 0x0469,
    0x046B, 0x046D, 0x046F, 0x0471, 0x0473, 0x0475, 0x0477, 0x0479, 0x047B, 0x047D, 0x047F, 0x0481,
    0x048B, 0x048D, 0x048F, 0x0491, 0x0493, 0x0495, 0x0497, 0x0499, 0x049B, 0x049D, 0x049F, 0x04A1,
    0x04A3, 0x04A5, 0x04A7, 0x04A9, 0x04AB, 0x04AD, 0x04AF, 0x04B1, 0x04B3, 0x04B5, 0x04B7, 0x04B9,
    0x04BB, 0x04BD, 0x04BF, 0x04CF, 0x04C2, 0x04C4, 0x04C6, 0x04C8, 0x04CA, 0x04CC, 0x04CE, 0x04D1,
    0x04D3, 0x04D5, 0x04D7, 0x04D9, 0x04DB, 0x04DD, 0x04DF, 0x04E1, 0x04E3, 0x04E5, 0x04E7, 0x04E9,
    0x04EB, 0x04ED, 0x04EF, 0x04F1, 0x04F3, 0x04F5, 0x04F7, 0x04F9, 0x04FB, 0x04FD, 0x04FF, 0x0501,
    0x0503, 0x0505, 0x0507, 0x0509, 0x050B, 0x050D, 0x050F, 0x0511, 0x0513, 0x0515, 0x0517, 0x0519,
    0x051B, 0x051D, 0x051F, 0x0521, 0x0523, 0x0525, 0x0527, 0x0529, 0x052B, 0x052D, 0x052F, 0x0561,
    0x0562, 0x0563, 0x0564, 0x0565, 0x0566, 0x0567, 0x0568, 0x0569, 0x056A, 0x056B, 0x056C, 0x056D,
    0x056E, 0x056F, 0x0570, 0x0571, 0x0572, 0x0573, 0x0574, 0x0575, 0x0576, 0x0577, 0x0578, 0x0579,
    0x057A, 0x057B, 0x057C, 0x057D, 0x057E, 0x057F, 0x0580, 0x0581, 0x0582, 0x0583, 0x0584, 0x0585,
    0x0586, 0x0565, 0x0582, 0x2D00, 0x2D01, 0x2D02, 0x2D03, 0x2D04, 0x2D05, 0x2D06, 0x2D07, 0x2D08,
    0x2D09, 0x2D0A, 0x2D0B, 0x2D0C, 0x2D0D, 0x2D0E, 0x2D0F, 0x2D10, 0x2D11, 0x2D12, 0x2D13, 0x2D14,
    0x2D15, 0x2D16, 0x2D17, 0x2D18, 0x2D19, 0x2D1A, 0x2D1B, 0x2D1C, 0x2D1D, 0x2D1E, 0x2D1F, 0x2D20,
    0x2D21, 0x2D22, 0x2D23, 0x2D24, 0x2D25, 0x2D27, 0x2D2D, 0x13F0, 0x13F1, 0x13F2, 0x13F3, 0x13F4,
    0x13F5, 0x0432, 0x0434, 0x043E, 0x0441, 0x0442, 0x0442, 0x044A, 0x0463, 0xA64B, 0x1C8A, 0x10D0,
    0x10D1, 0x10D2, 0x10D3, 0x10D4, 0x10D5, 0x10D6, 0x10D7, 0x10D8, 0x10D9, 0x10DA, 0x10DB, 0x10DC,
    0x10DD, 0x10DE, 0x10DF, 0x10E0, 0x10E1, 0x10E2, 0x10E3, 0x10E4, 0x10E5, 0x10E6, 0x10E7, 0x10E8,
    0x10E9, 0x10EA, 0x10EB, 0x10EC, 0x10ED, 0x10EE, 0x10EF, 0x10F0, 0x10F1, 0x10F2, 0x10F3, 0x10F4,
    0x10F5, 0x10F6, 0x10F7, 0x10F8, 0x10F9, 0x10FA, 0x10FD, 0x10FE, 0x10FF, 0x1E01, 0x1E03, 0x1E05,
    0x1E07, 0x1E09, 0x1E0B, 0x1E0D, 0x1E0F, 0x1E11, 0x1E13, 0x1E15, 0x1E17, 0x1E19, 0x1E1B, 0x1E1D,
    0x1E1F, 0x1E21, 0x1E23, 0x1E25, 0x1E27, 0x1E29, 0x1E2B, 0x1E2D, 0x1E2F, 0x1E31, 0x1E33, 0x1E35,
    0x1E37, 0x1E39, 0x1E3B, 0x1E3D, 0x1E3F, 0x1E41, 0x1E43, 0x1E45, 0x1E47, 0x1E49, 0x1E4B, 0x1E4D,
    0x1E4F, 0x1E51, 0x1E53, 0x1E55, 0x1E57, 0x1E59, 0x1E5B, 0x1E5D, 0x1E5F, 0x1E61, 0x1E63, 0x1E65,
    0x1E67, 0x1E69, 0x1E6B, 0x1E6D, 0x1E6F, 0x1E71, 0x1E73, 0x1E75, 0x1E77, 0x1E79, 0x1E7B, 0x1E7D,
    0x1E7F, 0x1E81, 0x1E83, 0x1E85, 0x1E87, 0x1E89, 0x1E8B, 0x1E8D, 0x1E8F, 0x1E91, 0x1E93, 0x1E95,
    0x0068, 0x0331, 0x0074, 0x0308, 0x0077, 0x030A, 0x0079, 0x030A, 0x0061, 0x02BE, 0x1E61, 0x0073,
    0x0073, 0x1EA1, 0x1EA3, 0x1EA5, 0x1EA7, 0x1EA9, 0x1EAB, 0x1EAD, 0x1EAF, 0x1EB1, 0x1EB3, 0x1EB5,
    0x1EB7, 0x1EB9, 0x1EBB, 0x1EBD, 0x1EBF, 0x1EC1, 0x1EC3, 0x1EC5, 0x1EC7, 0x1EC9, 0x1ECB, 0x1ECD,
    0x1ECF, 0x1ED1, 0x1ED3, 0x1ED5, 0x1ED7, 0x1ED9, 0x1EDB, 0x1EDD, 0x1EDF, 0x1EE1, 0x1EE3, 0x1EE5,
    0x1EE7, 0x1EE9, 0x1EEB, 0x1EED, 0x1EEF, 0x1EF1, 0x1EF3, 0x1EF5, 0x1EF7, 0x1EF9, 0x1EFB, 0x1EFD,
    0x1EFF, 0x1F00, 0x1F01, 0x1F02, 0x1F03, 0x1F04, 0x1F05, 0x1F06, 0x1F07, 0x1F10, 0x1F11, 0x1F12,
    0x1F13, 0x1F14, 0x1F15, 0x1F20, 0x1F21, 0x1F22, 0x1F23, 0x1F24, 0x1F25, 0x1F26, 0x1F27, 0x1F30,
    0x1F31, 0x1F32, 0x1F33, 0x1F34, 0x1F35, 0x1F36, 0x1F37, 0x1F40, 0x1F41, 0x1F42, 0x1F43, 0x1F44,
    0x1F45, 0x03C5, 0x0313, 0x03C5, 0x0313, 0x0300, 0x03C5, 0x0313, 0x0301, 0x03C5, 0x0313, 0x0342,
    0x1F51, 0x1F53, 0x1F55, 0x1F57, 0x1F60, 0x1F61, 0x1F62, 0x1F63, 0x1F64, 0x1F65, 0x1F66, 0x1F67,
    0x1F00, 0x03B9, 0x1F01, 0x03B9, 0x1F02, 0x03B9, 0x1F03, 0x03B9, 0x1F04, 0x03B9, 0x1F05, 0x03B9,
    0x1F06, 0x03B9, 0x1F07, 0x03B9, 0x1F00, 0x03B9, 0x1F01, 0x03B9, 0x1F02, 0x03B9, 0x1F03, 0x03B9,
    0x1F04, 0x03B9, 0x1F05, 0x03B9, 0x1F06, 0x03B9, 0x1F07, 0x03B9, 0x1F20, 0x03B9, 0x1F21, 0x03B9,
    0x1F22, 0x03B9, 0x1F23, 0x03B9, 0x1F24, 0x03B9, 0x1F25, 0x03B9, 0x1F26, 0x03B9, 0x1F27, 0x03B9,
    0x1F20, 0x03B9, 0x1F21, 0x03B9, 0x1F22, 0x03B9, 0x1F23, 0x03B9, 0x1F24, 0x03B9, 0x1F25, 0x03B9,
    0x1F26, 0x03B9, 0x1F27, 0x03B9, 0x1F60, 0x03B9, 0x1F61, 0x03B9, 0x1F62, 0x03B9, 0x1F63, 0x03B9,
    0x1F64, 0x03B9, 0x1F65, 0x03B9, 0x1F66, 0x03B9, 0x1F67, 0x03B9, 0x1F60, 0x03B9, 0x1F61, 0x03B9,
    0x1F62, 0x03B9, 0x1F63, 0x03B9, 0x1F64, 0x03B9, 0x1F65, 0x03B9, 0x1F66, 0x03B9, 0x1F67, 0x03B9,
    0x1F70, 0x03B9, 0x03B1, 0x03B9, 0x03AC, 0x03B9, 0x03B1, 0x0342, 0x03B1, 0x0342, 0x03B9, 0x1FB0,
    0x1FB1, 0x1F70, 0x1F71, 0x03B1, 0x03B9, 0x03B9, 0x1F74, 0x03B9, 0x03B7, 0x03B9, 0x03AE, 0x03B9,
    0x03B7, 0x0342, 0x03B7, 0x0342, 0x03B9, 0x1F72, 0x1F73, 0x1F74, 0x1F75, 0x03B7, 0x03B9, 0x03B9,
    0x0308, 0x0300, 0x03B9, 0x0308, 0x0301, 0x03B9, 0x0342, 0x03B9, 0x0308, 0x0342, 0x1FD0, 0x1FD1,
    0x1F76, 0x1F77, 0x03C5, 0x0308, 0x0300, 0x03C5, 0x0308, 0x0301, 0x03C1, 0x0313, 0x03C5, 0x0342,
    0x03C5, 0x0308, 0x0342, 0x1FE0, 0x1FE1, 0x1F7A, 0x1F7B, 0x1FE5, 0x1F7C, 0x03B9, 0x03C9, 0x03B9,
    0x03CE, 0x03B9, 0x03C9, 0x0342, 0x03C9, 0x0342, 0x03B9, 0x1F78, 0x1F79, 0x1F7C, 0x1F7D, 0x03C9,
    0x03B9, 0x03C9, 0x006B, 0x00E5, 0x214E, 0x2170, 0x2171, 0x2172, 0x2173, 0x2174, 0x2175, 0x2176,
    0x2177, 0x2178, 0x2179, 0x217A, 0x217B, 0x217C, 0x217D, 0x217E, 0x217F, 0x2184, 0x24D0, 0x24D1,
    0x24D2, 0x24D3, 0x24D4, 0x24D5, 0x24D6, 0x24D7, 0x24D8, 0x24D9, 0x24DA, 0x24DB, 0x24DC, 0x24DD,
    0x24DE, 0x24DF, 0x24E0, 0x24E1, 0x24E2, 0x24E3, 0x24E4, 0x24E5, 0x24E6, 0x24E7, 0x24E8, 0x24E9,
    0x2C30, 0x2C31, 0x2C32, 0x2C33, 0x2C34, 0x2C35, 0x2C36, 0x2C37, 0x2C38, 0x2C39, 0x2C3A, 0x2C3B,
    0x2C3C, 0x2C3D, 0x2C3E, 0x2C3F, 0x2C40, 0x2C41, 0x2C42, 0x2C43, 0x2C44, 0x2C45, 0x2C46, 0x2C47,
    0x2C48, 0x2C49, 0x2C4A, 0x2C4B, 0x2C4C, 0x2C4D, 0x2C4E, 0x2C4F, 0x2C50, 0x2C51, 0x2C52, 0x2C53,
    0x2C54, 0x2C55, 0x2C56, 0x2C57, 0x2C58, 0x2C59, 0x2C5A, 0x2C5B, 0x2C5C, 0x2C5D, 0x2C5E, 0x2C5F,
    0x2C61, 0x026B, 0x1D7D, 0x027D, 0x2C68, 0x2C6A, 0x2C6C, 0x0251, 0x0271, 0x0250, 0x0252, 0x2C73,
    0x2C76, 0x023F, 0x0240, 0x2C81, 0x2C83, 0x2C85, 0x2C87, 0x2C89, 0x2C8B, 0x2C8D, 0x2C8F, 0x2C91,
    0x2C93, 0x2C95, 0x2C97, 0x2C99, 0x2C9B, 0x2C9D, 0x2C9F, 0x2CA1, 0x2CA3, 0x2CA5, 0x2CA7, 0x2CA9,
    0x2CAB, 0x2CAD, 0x2CAF, 0x2CB1, 0x2CB3, 0x2CB5, 0x2CB7, 0x2CB9, 0x2CBB, 0x2CBD, 0x2CBF, 0x2CC1,
    0x2CC3, 0x2CC5, 0x2CC7, 0x2CC9, 0x2CCB, 0x2CCD, 0x2CCF, 0x2CD1, 0x2CD3, 0x2CD5, 0x2CD7, 0x2CD9,
    0x2CDB, 0x2CDD, 0x2CDF, 0x2CE1, 0x2CE3, 0x2CEC, 0x2CEE, 0x2CF3, 0xA641, 0xA643, 0xA645, 0xA647,
    0xA649, 0xA64B, 0xA64D, 0xA64F, 0xA651, 0xA653, 0xA655, 0xA657, 0xA659, 0xA65B, 0xA65D, 0xA65F,
    0xA661, 0xA663, 0xA665, 0xA667, 0xA669, 0xA66B, 0xA66D, 0xA681, 0xA683, 0xA685, 0xA687, 0xA689,
    0xA68B, 0xA68D, 0xA68F, 0xA691, 0xA693, 0xA695, 0xA697, 0xA699, 0xA69B, 0xA723, 0xA725, 0xA727,
    0xA729, 0xA72B, 0xA72D, 0xA72F, 0xA733, 0xA735, 0xA737, 0xA739, 0xA73B, 0xA73D, 0xA73F, 0xA741,
    0xA743, 0xA745, 0xA747, 0xA749, 0xA74B, 0xA74D, 0xA74F, 0xA751, 0xA753, 0xA755, 0xA757, 0xA759,
    0xA75B, 0xA75D, 0xA75F, 0xA761, 0xA763, 0xA765, 0xA767, 0xA769, 0xA76B, 0xA76D, 0xA76F, 0xA77A,
    0xA77C, 0x1D79, 0xA77F, 0xA781, 0xA783, 0xA785, 0xA787, 0xA78C, 0x0265, 0xA791, 0xA793, 0xA797,
    0xA799, 0xA79B, 0xA79D, 0xA79F, 0xA7A1, 0xA7A3, 0xA7A5, 0xA7A7, 0xA7A9, 0x0266, 0x025C, 0x0261,
    0x026C, 0x026A, 0x029E, 0x0287, 0x029D, 0xAB53, 0xA7B5, 0xA7B7, 0xA7B9, 0xA7BB, 0xA7BD, 0xA7BF,
    0xA7C1, 0xA7C3, 0xA794, 0x0282, 0x1D8E, 0xA7C8, 0xA7CA, 0x0264, 0xA7CD, 0xA7CF, 0xA7D1, 0xA7D3,
    0xA7D5, 0xA7D7, 0xA7D9, 0xA7DB, 0x019B, 0x0277, 0x027C, 0xA7F6, 0xAB4B, 0xAB4C, 0x13A0, 0x13A1,
    0x13A2, 0x13A3, 0x13A4, 0x13A5, 0x13A6, 0x13A7, 0x13A8, 0x13A9, 0x13AA, 0x13AB, 0x13AC, 0x13AD,
    0x13AE, 0x13AF, 0x13B0, 0x13B1, 0x13B2, 0x13B3, 0x13B4, 0x13B5, 0x13B6, 0x13B7, 0x13B8, 0x13B9,
    0x13BA, 0x13BB, 0x13BC, 0x13BD, 0x13BE, 0x13BF, 0x13C0, 0x13C1, 0x13C2, 0x13C3, 0x13C4, 0x13C5,
    0x13C6, 0x13C7, 0x13C8, 0x13C9, 0x13CA, 0x13CB, 0x13CC, 0x13CD, 0x13CE, 0x13CF, 0x13D0, 0x13D1,
    0x13D2, 0x13D3, 0x13D4, 0x13D5, 0x13D6, 0x13D7, 0x13D8, 0x13D9, 0x13DA, 0x13DB, 0x13DC, 0x13DD,
    0x13DE, 0x13DF, 0x13E0, 0x13E1, 0x13E2, 0x13E3, 0x13E4, 0x13E5, 0x13E6, 0x13E7, 0x13E8, 0x13E9,
    0x13EA, 0x13EB, 0x13EC, 0x13ED, 0x13EE, 0x13EF, 0x0066, 0x0066, 0x0066, 0x0069, 0x0066, 0x006C,
    0x0066, 0x0066, 0x0069, 0x0066, 0x0066, 0x006C, 0x0073, 0x0074, 0x0073, 0x0074, 0x0574, 0x0576,
    0x0574, 0x0565, 0x0574, 0x056B, 0x057E, 0x0576, 0x0574, 0x056D, 0xFF41, 0xFF42, 0xFF43, 0xFF44,
    0xFF45, 0xFF46, 0xFF47, 0xFF48, 0xFF49, 0xFF4A, 0xFF4B, 0xFF4C, 0xFF4D, 0xFF4E, 0xFF4F, 0xFF50,
    0xFF51, 0xFF52, 0xFF53, 0xFF54, 0xFF55, 0xFF56, 0xFF57, 0xFF58, 0xFF59, 0xFF5A, 0x10428,
    0x10429, 0x1042A, 0x1042B, 0x1042C, 0x1042D, 0x1042E, 0x1042F, 0x10430, 0x10431, 0x10432,
    0x10433, 0x10434, 0x10435, 0x10436, 0x10437, 0x10438, 0x10439, 0x1043A, 0x1043B, 0x1043C,
    0x1043D, 0x1043E, 0x1043F, 0x10440, 0x10441, 0x10442, 0x10443, 0x10444, 0x10445, 0x10446,
    0x10447, 0x10448, 0x10449, 0x1044A, 0x1044B, 0x1044C, 0x1044D, 0x1044E, 0x1044F, 0x104D8,
    0x104D9, 0x104DA, 0x104DB, 0x104DC, 0x104DD, 0x104DE, 0x104DF, 0x104E0, 0x104E1, 0x104E2,
    0x104E3, 0x104E4, 0x104E5, 0x104E6, 0x104E7, 0x104E8, 0x104E9, 0x104EA, 0x104EB, 0x104EC,
    0x104ED, 0x104EE, 0x104EF, 0x104F0, 0x104F1, 0x104F2, 0x104F3, 0x104F4, 0x104F5, 0x104F6,
    0x104F7, 0x104F8, 0x104F9, 0x104FA, 0x104FB, 0x10597, 0x10598, 0x10599, 0x1059A, 0x1059B,
    0x1059C, 0x1059D, 0x1059E, 0x1059F, 0x105A0, 0x105A1, 0x105A3, 0x105A4, 0x105A5, 0x105A6,
    0x105A7, 0x105A8, 0x105A9, 0x105AA, 0x105AB, 0x105AC, 0x105AD, 0x105AE, 0x105AF, 0x105B0,
    0x105B1, 0x105B3, 0x105B4, 0x105B5, 0x105B6, 0x105B7, 0x105B8, 0x105B9, 0x105BB, 0x105BC,
    0x10CC0, 0x10CC1, 0x10CC2, 0x10CC3, 0x10CC4, 0x10CC5, 0x10CC6, 0x10CC7, 0x10CC8, 0x10CC9,
    0x10CCA, 0x10CCB, 0x10CCC, 0x10CCD, 0x10CCE, 0x10CCF, 0x10CD0, 0x10CD1, 0x10CD2, 0x10CD3,
    0x10CD4, 0x10CD5, 0x10CD6, 0x10CD7, 0x10CD8, 0x10CD9, 0x10CDA, 0x10CDB, 0x10CDC, 0x10CDD,
    0x10CDE, 0x10CDF, 0x10CE0, 0x10CE1, 0x10CE2, 0x10CE3, 0x10CE4, 0x10CE5, 0x10CE6, 0x10CE7,
    0x10CE8, 0x10CE9, 0x10CEA, 0x10CEB, 0x10CEC, 0x10CED, 0x10CEE, 0x10CEF, 0x10CF0, 0x10CF1,
    0x10CF2, 0x10D70, 0x10D71, 0x10D72, 0x10D73, 0x10D74, 0x10D75, 0x10D76, 0x10D77, 0x10D78,
    0x10D79, 0x10D7A, 0x10D7B, 0x10D7C, 0x10D7D, 0x10D7E, 0x10D7F, 0x10D80, 0x10D81, 0x10D82,
    0x10D83, 0x10D84, 0x10D85, 0x118C0, 0x118C1, 0x118C2, 0x118C3, 0x118C4, 0x118C5, 0x118C6,
    0x118C7, 0x118C8, 0x118C9, 0x118CA, 0x118CB, 0x118CC, 0x118CD, 0x118CE, 0x118CF, 0x118D0,
    0x118D1, 0x118D2, 0x118D3, 0x118D4, 0x118D5, 0x118D6, 0x118D7, 0x118D8, 0x118D9, 0x118DA,
    0x118DB, 0x118DC, 0x118DD, 0x118DE, 0x118DF, 0x16E60, 0x16E61, 0x16E62, 0x16E63, 0x16E64,
    0x16E65, 0x16E66, 0x16E67, 0x16E68, 0x16E69, 0x16E6A, 0x16E6B, 0x16E6C, 0x16E6D, 0x16E6E,
    0x16E6F, 0x16E70, 0x16E71, 0x16E72, 0x16E73, 0x16E74, 0x16E75, 0x16E76, 0x16E77, 0x16E78,
    0x16E79, 0x16E7A, 0x16E7B, 0x16E7C, 0x16E7D, 0x16E7E, 0x16E7F, 0x16EBB, 0x16EBC, 0x16EBD,
    0x16EBE, 0x16EBF, 0x16EC0, 0x16EC1, 0x16EC2, 0x16EC3, 0x16EC4, 0x16EC5, 0x16EC6, 0x16EC7,
    0x16EC8, 0x16EC9, 0x16ECA, 0x16ECB, 0x16ECC, 0x16ECD, 0x16ECE, 0x16ECF, 0x16ED0, 0x16ED1,
    0x16ED2, 0x16ED3, 0x1DF41, 0x1DF49, 0x1DF4B, 0x1DF4E, 0x1DF52, 0x1DF69, 0x1DF6B, 0x1DF6D,
    0x1DF6F, 0x1DF73, 0x1DF75, 0x1DF77, 0x1DF79, 0x1DF7B, 0x1DF7D, 0x1DF7F, 0x0073, 0x0073,
    0x1E922, 0x1E923, 0x1E924, 0x1E925, 0x1E926, 0x1E927, 0x1E928, 0x1E929, 0x1E92A, 0x1E92B,
    0x1E92C, 0x1E92D, 0x1E92E, 0x1E92F, 0x1E930, 0x1E931, 0x1E932, 0x1E933, 0x1E934, 0x1E935,
    0x1E936, 0x1E937, 0x1E938, 0x1E939, 0x1E93A, 0x1E93B, 0x1E93C, 0x1E93D, 0x1E93E, 0x1E93F,
    0x1E940, 0x1E941, 0x1E942, 0x1E943,
];

// `Emoji_Presentation` set ranges from emoji-data.txt.
const EMOJI_PRESENTATION: &[(u32, u32)] = &[
    (0x231A, 0x231B),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1E6, 0x1F1FF),
    (0x1F201, 0x1F201),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F236),
    (0x1F238, 0x1F23A),
    (0x1F250, 0x1F251),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D9),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FAC6),
    (0x1FAC8, 0x1FAC8),
    (0x1FACC, 0x1FADD),
    (0x1FADF, 0x1FAEB),
    (0x1FAEF, 0x1FAFA),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn brk(prev: u32, cur: u32) -> bool {
        let mut state = BreakState::default();
        grapheme_break_no_control(
            properties(prev).grapheme_break,
            properties(cur).grapheme_break,
            &mut state,
        )
    }

    #[test]
    fn grapheme_break_emoji_modifier() {
        // Emoji and modifier.
        assert!(!brk(0x261D, 0x1F3FF));

        // Non-emoji and emoji modifier.
        assert!(brk(0x22, 0x1F3FF));
    }

    #[test]
    fn long_emoji_zwj_sequences() {
        let cps = [
            0x1F469,
            0x200D,
            0x1F469,
            0x200D,
            0x1F467,
            0x200D,
            0x1F466,
            b'_' as u32,
        ];
        let mut state = BreakState::default();
        let mut prev = cps[0];

        for &cur in &cps[1..] {
            let is_break = grapheme_break_no_control(
                properties(prev).grapheme_break,
                properties(cur).grapheme_break,
                &mut state,
            );

            // Everything through the final emoji is one cluster; the
            // underscore breaks.
            if cur == b'_' as u32 {
                assert!(is_break);
            } else {
                assert!(!is_break);
            }

            prev = cur;
        }
    }

    #[test]
    fn grapheme_width_variation_selectors() {
        assert_eq!(
            GraphemeWidthEffect::Wide,
            grapheme_width_effect(0x2764, 0xFE0F)
        );
        assert_eq!(
            GraphemeWidthEffect::Narrow,
            grapheme_width_effect(0x23, 0xFE0E)
        );
        assert_eq!(
            GraphemeWidthEffect::Ignore,
            grapheme_width_effect(b'x' as u32, 0xFE0F)
        );

        assert_eq!(
            GraphemeWidth { len: 2, width: 2 },
            grapheme_width(&[0x2764, 0xFE0F])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 2 },
            grapheme_width(&[0x23, 0xFE0F])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 1 },
            grapheme_width(&[b'x' as u32, 0xFE0F])
        );
        assert_eq!(
            GraphemeWidth { len: 3, width: 1 },
            grapheme_width(&[b'x' as u32, 0xFE0F, 0xFE0F])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 1 },
            grapheme_width(&[0x23, 0xFE0E])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 1 },
            grapheme_width(&[0x231A, 0xFE0E])
        );
        assert_eq!(
            GraphemeWidth { len: 3, width: 1 },
            grapheme_width(&[0x231A, 0xFE0E, 0xFE0F])
        );
        assert_eq!(
            GraphemeWidth { len: 4, width: 2 },
            grapheme_width(&[0x1F3F4, 0x200D, 0x2620, 0xFE0F])
        );
    }

    #[test]
    fn grapheme_width_emoji_sequences() {
        assert_eq!(
            GraphemeWidth { len: 5, width: 2 },
            grapheme_width(&[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467])
        );
        assert_eq!(
            GraphemeWidth { len: 3, width: 2 },
            grapheme_width(&[0x23, 0xFE0F, 0x20E3])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 1 },
            grapheme_width(&[b'1' as u32, 0x20E3])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 2 },
            grapheme_width(&[0x1F44B, 0x1F3FF])
        );
    }

    #[test]
    fn grapheme_width_spacing_marks_can_widen_narrow_clusters() {
        let mark = (0..0x110000u32).find(|&cp| {
            let props = properties(cp);
            if props.width != 1 || props.width_zero_in_grapheme {
                return false;
            }

            !brk(b'a' as u32, cp)
        });

        let cp = mark.expect("a spacing mark that does not break after 'a'");
        let props = properties(cp);
        assert_eq!(1, props.width);
        assert!(!props.width_zero_in_grapheme);
        assert_eq!(
            GraphemeWidth { len: 2, width: 2 },
            grapheme_width(&[b'a' as u32, cp])
        );
    }

    #[test]
    fn grapheme_width_segmentation() {
        assert_eq!(
            GraphemeWidth { len: 1, width: 1 },
            grapheme_width(&[b'a' as u32])
        );
        assert_eq!(
            GraphemeWidth { len: 1, width: 1 },
            grapheme_width(&[b'a' as u32, b'b' as u32])
        );
        assert_eq!(
            GraphemeWidth { len: 2, width: 2 },
            grapheme_width(&[0x1F1E6, 0x1F1E7, 0x1F1E8])
        );
        assert_eq!(
            GraphemeWidth { len: 1, width: 2 },
            grapheme_width(&[0x1F1E8])
        );
        assert_eq!(GraphemeWidth { len: 0, width: 0 }, grapheme_width(&[]));
        assert_eq!(
            GraphemeWidth { len: 2, width: 0 },
            grapheme_width(&[0x0301, 0x0302])
        );
    }

    #[test]
    fn grapheme_width_invalid_codepoints_stand_alone() {
        assert_eq!(
            GraphemeWidth { len: 1, width: 1 },
            grapheme_width(&[0x110000, 0x0301])
        );
        assert_eq!(
            GraphemeWidth { len: 1, width: 1 },
            grapheme_width(&[b'a' as u32, 0x110000])
        );
    }

    #[test]
    fn indexed_width_matches_unicode_ranges() {
        for cp in (0..=0x110000).chain([u32::MAX]) {
            let expected = if zero_in_grapheme(cp)
                && !matches!(
                    grapheme_break_property(cp),
                    GraphemeBreak::emoji_modifier | GraphemeBreak::prepend
                ) {
                0
            } else {
                width_standalone(cp).min(2)
            };
            assert_eq!(width(cp), expected, "U+{cp:04X}");
        }
    }

    #[test]
    fn codepoint_width() {
        // Narrow (width 1).
        assert_eq!(1, width(u32::from(b'a')));
        assert_eq!(1, width(u32::from(b' ')));
        assert_eq!(1, width(0x10FFFF));

        // C0/C1 control characters (width 0).
        assert_eq!(0, width(0x00));
        assert_eq!(0, width(0x07));
        assert_eq!(0, width(0x1B));
        assert_eq!(0, width(0x7F));
        assert_eq!(0, width(0x80));

        // Zero-width codepoints.
        assert_eq!(0, width(0x0301));
        assert_eq!(0, width(0x200B));
        assert_eq!(0, width(0x200D));
        assert_eq!(0, width(0xFE0F));
        assert_eq!(0, width(0xD800));

        // Wide (width 2).
        assert_eq!(2, width(0x4E00));
        assert_eq!(2, width(0xFF21));
        assert_eq!(2, width(0xAC00));
        assert_eq!(2, width(0x1F600));
        assert_eq!(2, width(0x1F1E6));
        assert_eq!(2, width(0x2E3B));
    }
}
