//! Keep track of the location of tabstops.
//!
//! This is implemented as a bit set. There is a preallocation segment that is
//! used for almost all screen sizes. Then there is a dynamically allocated
//! segment if the screen is larger than the preallocation amount.
//!
//! In reality, tabstops don't need to be the most performant in any metric.
//! This implementation tries to balance denser memory usage (by using a bitset)
//! and minimizing unnecessary allocations.
//!
//! This is a port of `src/terminal/Tabstops.zig`.
//!
//! # Divergence from Ghostty
//!
//! The dynamic segment is an owned [`Vec<Unit>`] rather than a slice backed by
//! a caller-provided allocator. There is no `deinit`; dropping the value
//! releases the memory.
//!
//! Consequently, [`Tabstops::init`] and [`Tabstops::resize`] take no allocator
//! and are infallible. Rust's global allocator aborts (or panics) when
//! allocation fails instead of returning `error.OutOfMemory`, so the tripwire
//! failure-injection used by the upstream resize test has no equivalent here.

/// Unit is the type we use per tabstop unit (see module docs).
type Unit = u8;

/// The number of bits in one unit (and therefore the number of columns
/// covered by one entry).
const UNIT_BITS: usize = u8::BITS as usize;

/// The number of columns we preallocate for. This is kind of high which costs
/// us some memory, but this is more columns than my 6k monitor at 12-point font
/// size, so this should prevent allocation in almost all real world scenarios
/// for the price of wasting at most (columns / sizeOf(Unit)) bytes.
const PREALLOC_COLUMNS: usize = 512;

/// The number of entries we need for our preallocation.
const PREALLOC_COUNT: usize = PREALLOC_COLUMNS / UNIT_BITS;

/// We precompute all the possible masks since we never use a huge bit size.
const MASKS: [Unit; UNIT_BITS] = {
    let mut res = [0; UNIT_BITS];
    let mut i = 0;
    while i < UNIT_BITS {
        res[i] = 1 << i;
        i += 1;
    }
    res
};

/// The tabstop bit set for one terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tabstops {
    /// The number of columns this tabstop is set to manage. Use
    /// [`resize`](Self::resize) to change this number.
    pub cols: usize,

    /// Preallocated tab stops.
    prealloc_stops: [Unit; PREALLOC_COUNT],

    /// Dynamically expanded stops above prealloc stops.
    dynamic_stops: Vec<Unit>,
}

impl Default for Tabstops {
    fn default() -> Self {
        Self {
            cols: 0,
            prealloc_stops: [0; PREALLOC_COUNT],
            dynamic_stops: Vec::new(),
        }
    }
}

/// Returns the entry in the stops array that would contain this column.
const fn entry(col: usize) -> usize {
    col / UNIT_BITS
}

const fn index(col: usize) -> usize {
    col % UNIT_BITS
}

impl Tabstops {
    /// Create tabstops for `cols` columns with the initial tabstops spaced
    /// every `interval` columns.
    pub fn init(cols: usize, interval: usize) -> Self {
        let mut res = Self::default();
        res.resize(cols);
        res.reset(interval);
        res
    }

    /// Set the tabstop at a certain column. The columns are 0-indexed.
    pub fn set(&mut self, col: usize) {
        let i = entry(col);
        let idx = index(col);
        if i < PREALLOC_COUNT {
            self.prealloc_stops[i] |= MASKS[idx];
            return;
        }

        let dynamic_i = i - PREALLOC_COUNT;
        assert!(dynamic_i < self.dynamic_stops.len());
        self.dynamic_stops[dynamic_i] |= MASKS[idx];
    }

    /// Unset the tabstop at a certain column. The columns are 0-indexed.
    pub fn unset(&mut self, col: usize) {
        let i = entry(col);
        let idx = index(col);
        if i < PREALLOC_COUNT {
            self.prealloc_stops[i] &= !MASKS[idx];
            return;
        }

        let dynamic_i = i - PREALLOC_COUNT;
        assert!(dynamic_i < self.dynamic_stops.len());
        self.dynamic_stops[dynamic_i] &= !MASKS[idx];
    }

    /// Get the value of a tabstop at a specific column. The columns are
    /// 0-indexed.
    pub fn get(&self, col: usize) -> bool {
        let i = entry(col);
        let idx = index(col);
        let mask = MASKS[idx];
        let unit = if i < PREALLOC_COUNT {
            self.prealloc_stops[i]
        } else {
            let dynamic_i = i - PREALLOC_COUNT;
            assert!(dynamic_i < self.dynamic_stops.len());
            self.dynamic_stops[dynamic_i]
        };

        unit & mask == mask
    }

    /// Resize this to support up to `cols` columns.
    ///
    /// Unlike the Zig original this cannot fail; see the module docs.
    // TODO: needs interval to set new tabstops
    pub fn resize(&mut self, cols: usize) {
        // Do nothing if it fits.
        if cols <= PREALLOC_COLUMNS {
            self.cols = cols;
            return;
        }

        // Number of units needed beyond the preallocated columns.
        let dynamic_count = (cols - PREALLOC_COLUMNS).div_ceil(UNIT_BITS);
        if dynamic_count <= self.dynamic_stops.len() {
            self.cols = cols;
            return;
        }

        // Growing zero-fills only the new units, preserving existing
        // tabstops.
        self.dynamic_stops.resize(dynamic_count, 0);
        self.cols = cols;
    }

    /// Return the maximum number of columns this can support currently.
    pub const fn capacity(&self) -> usize {
        (PREALLOC_COUNT + self.dynamic_stops.len()) * UNIT_BITS
    }

    /// Unset all tabstops and then reset the initial tabstops to the given
    /// interval. An interval of 0 sets no tabstops.
    pub fn reset(&mut self, interval: usize) {
        self.prealloc_stops.fill(0);
        self.dynamic_stops.fill(0);

        if interval == 0 || self.cols <= 1 {
            return;
        }

        let mut i = interval;
        while i < self.cols - 1 {
            self.set(i);
            i += interval;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        let mut t = Tabstops::default();
        assert_eq!(0, entry(4));
        assert_eq!(1, entry(8));
        assert_eq!(0, index(0));
        assert_eq!(1, index(1));
        assert_eq!(1, index(9));

        assert_eq!(0b0000_1000u8, MASKS[3]);
        assert_eq!(0b0001_0000u8, MASKS[4]);

        assert!(!t.get(4));
        t.set(4);
        assert!(t.get(4));
        assert!(!t.get(3));

        t.reset(0);
        assert!(!t.get(4));

        t.set(4);
        assert!(t.get(4));
        t.unset(4);
        assert!(!t.get(4));

        // Unsetting a column with no tabstop should be a no-op, not a toggle.
        t.unset(4);
        assert!(!t.get(4));
    }

    #[test]
    fn dynamic_allocations() {
        let mut t = Tabstops::default();

        // Grow by less than one unit to verify the allocation rounds up.
        let cap = t.capacity();
        t.resize(cap + 5);
        assert_eq!(cap + UNIT_BITS, t.capacity());

        // Set something that was out of range of the first.
        t.set(cap + 4);
        assert!(t.get(cap + 4));
        assert!(!t.get(cap + 3));

        // Unsetting a column with no tabstop should be a no-op, not a toggle.
        t.unset(cap + 3);
        assert!(!t.get(cap + 3));

        // Growing again preserves existing stops and clears the new unit.
        t.resize(cap + UNIT_BITS + 1);
        assert!(t.get(cap + 4));
        assert!(!t.get(cap + UNIT_BITS));

        // Prealloc still works.
        assert!(!t.get(5));
    }

    #[test]
    fn resize_to_existing_capacity_does_not_allocate() {
        // Ghostty uses a `FixedBufferAllocator` sized for exactly one dynamic
        // allocation to prove this. An owned `Vec` cannot be constrained that
        // way, so the equivalent check is that the second resize leaves the
        // dynamic segment and its capacity untouched.
        let mut t = Tabstops::default();

        t.resize(PREALLOC_COLUMNS * 2);
        let len = t.dynamic_stops.len();
        let capacity = t.dynamic_stops.capacity();

        t.resize(PREALLOC_COLUMNS * 2);
        assert_eq!(len, t.dynamic_stops.len());
        assert_eq!(capacity, t.dynamic_stops.capacity());
        assert_eq!(PREALLOC_COLUMNS * 2, t.cols);
    }

    #[test]
    fn interval() {
        let t = Tabstops::init(80, 4);
        assert!(!t.get(0));
        assert!(t.get(4));
        assert!(!t.get(5));
        assert!(t.get(8));
    }

    #[test]
    fn interval_with_zero_columns() {
        let t = Tabstops::init(0, 8);
        assert_eq!(0, t.cols);
    }

    #[test]
    fn count_on_80() {
        // https://superuser.com/questions/710019/why-there-are-11-tabstops-on-a-80-column-console

        let t = Tabstops::init(80, 8);

        // Count the tabstops.
        let count = (0..80).filter(|&i| t.get(i)).count();
        assert_eq!(9, count);
    }

    #[test]
    fn resize_alloc_failure_preserves_state() {
        // Ghostty injects an allocation failure with its tripwire framework
        // and verifies that `cols` is not corrupted. With an owned `Vec`,
        // allocation failure aborts the process (see the module docs), so the
        // failure path is not observable and the test cannot be reproduced as
        // written.
        //
        // The behavioral invariant that remains testable is that `cols` is
        // only updated as part of a successful resize and that existing
        // tabstops survive the growth.
        let mut t = Tabstops::init(80, 8);
        let original_cols = t.cols;
        assert_eq!(80, original_cols);

        t.resize(PREALLOC_COLUMNS * 2);
        assert_eq!(PREALLOC_COLUMNS * 2, t.cols);

        // The preallocated tabstops from `init` are still present.
        assert!(t.get(8));
        assert!(!t.get(9));
    }
}
