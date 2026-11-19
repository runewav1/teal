//! Pieces of the VT parser.
//!
//! This is a partial port of `src/terminal/Parser.zig`. It currently contains
//! the parameter-separator bitset used by SGR parsing; the rest of the parser
//! will be ported separately.

/// The maximum number of CSI/DCS parameters retained for a single sequence.
pub const MAX_PARAMS: usize = 24;

/// The separator used between CSI parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sep {
    Semicolon = 0,
    Colon = 1,
}

/// A set of parameter indexes that were followed by a colon separator rather
/// than a semicolon.
///
/// This is `std.bit_set.Static(MAX_PARAMS)` in Ghostty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SepList {
    bits: u32,
}

impl SepList {
    /// An empty separator list.
    pub const EMPTY: Self = Self { bits: 0 };

    /// Mark the separator after parameter `idx` as a colon.
    pub fn set(&mut self, idx: usize) {
        debug_assert!(idx < MAX_PARAMS);
        self.bits |= 1 << idx;
    }

    /// Mark the separator after parameter `idx` as a semicolon.
    pub fn unset(&mut self, idx: usize) {
        debug_assert!(idx < MAX_PARAMS);
        self.bits &= !(1 << idx);
    }

    /// Return true if the separator after parameter `idx` is a colon.
    ///
    /// Indexes outside the valid range have no separator.
    pub fn is_set(&self, idx: usize) -> bool {
        idx < MAX_PARAMS && self.bits & (1 << idx) != 0
    }

    /// Remove all separators.
    pub fn clear(&mut self) {
        self.bits = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sep_list() {
        let mut list = SepList::EMPTY;
        assert!(!list.is_set(0));
        assert!(!list.is_set(1));

        list.set(0);
        list.set(1);
        assert!(list.is_set(0));
        assert!(list.is_set(1));
        assert!(!list.is_set(2));
        assert!(!list.is_set(MAX_PARAMS));

        list.unset(0);
        assert!(!list.is_set(0));
        assert!(list.is_set(1));

        list.clear();
        assert!(!list.is_set(1));
    }
}
