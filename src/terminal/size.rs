//! Sizes and offset helpers shared by terminal page structures.
//!
//! This is a port of `src/terminal/size.zig`.

use std::marker::PhantomData;
use std::mem::align_of;

/// The maximum size of a page in bytes.
///
/// We use a `u32` because all offsets in a page must fit in the offset integer
/// type, and because 4 GiB is a reasonable upper bound for a terminal page.
pub const MAX_PAGE_SIZE: u32 = u32::MAX;

/// The integer type that can contain the maximum memory offset in bytes,
/// derived from the maximum terminal page size.
pub type OffsetInt = u32;

/// Total number of cells that are possible in each dimension (row/column).
pub type CellCountInt = u16;

/// Total number of styles that are possible in a page.
pub type StyleCountInt = u16;

/// Total number of hyperlinks that are possible in a page.
pub type HyperlinkCountInt = u16;

/// Total number of bytes that can be taken up by grapheme data.
pub type GraphemeBytesInt = u32;

/// Total number of bytes that can be taken up by string data.
pub type StringBytesInt = u32;

/// The offset from the base address of the page to the start of some data.
///
/// The offset is typed so callers cannot accidentally use it with the wrong
/// base type. The type parameter is only a compile-time marker and does not
/// affect the four-byte representation.
#[repr(transparent)]
pub struct Offset<T> {
    pub offset: OffsetInt,
    marker: PhantomData<fn() -> T>,
}

impl<T> Offset<T> {
    /// Create an offset from a raw byte offset.
    pub const fn new(offset: OffsetInt) -> Self {
        Self {
            offset,
            marker: PhantomData,
        }
    }

    /// Return a pointer to the start of the data.
    ///
    /// The offset must be properly aligned for `T`; this is required by the
    /// page layout. The caller must ensure the resulting pointer is within the
    /// backing allocation and that `T` is valid at that address.
    ///
    /// # Safety
    ///
    /// `base` must point to the start of the backing allocation used to
    /// compute this offset.
    pub unsafe fn ptr(self, base: *mut u8) -> *mut T {
        // Preserve pointer provenance: do the arithmetic on the pointer rather
        // than round-tripping through `usize`.
        let ptr = unsafe { base.add(self.offset as usize) }.cast::<T>();
        assert!((ptr as usize).is_multiple_of(align_of::<T>()));
        ptr
    }

    /// Return a const pointer to the start of the data.
    ///
    /// # Safety
    ///
    /// Same requirements as [`Offset::ptr`].
    pub unsafe fn ptr_const(self, base: *const u8) -> *const T {
        unsafe { self.ptr(base as *mut u8).cast_const() }
    }
}

impl<T> Copy for Offset<T> {}

impl<T> Clone for Offset<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Default for Offset<T> {
    fn default() -> Self {
        Self::new(0)
    }
}

impl<T> PartialEq for Offset<T> {
    fn eq(&self, other: &Self) -> bool {
        self.offset == other.offset
    }
}

impl<T> Eq for Offset<T> {}

impl<T> std::hash::Hash for Offset<T> {
    /// Hashes only the raw offset. The type marker is not part of the value.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.offset.hash(state);
    }
}

impl<T> std::fmt::Debug for Offset<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Offset").field(&self.offset).finish()
    }
}

/// A slice stored as a base offset and a length.
///
/// This is the Rust equivalent of `Offset(T).Slice` in Ghostty.
#[repr(C)]
pub struct OffsetSlice<T> {
    pub offset: Offset<T>,
    pub len: usize,
    marker: PhantomData<fn() -> T>,
}

impl<T> OffsetSlice<T> {
    /// Create an empty slice at the given offset.
    pub const fn new(offset: Offset<T>, len: usize) -> Self {
        Self {
            offset,
            len,
            marker: PhantomData,
        }
    }

    /// Return the slice for the data.
    ///
    /// # Safety
    ///
    /// `base` must point to the start of the backing allocation, the offset
    /// must be aligned, and the range must contain `len` initialized `T`
    /// values.
    pub unsafe fn slice<'a>(self, base: *mut u8) -> &'a [T] {
        unsafe { std::slice::from_raw_parts(self.offset.ptr(base), self.len) }
    }

    /// Return the mutable slice for the data.
    ///
    /// # Safety
    ///
    /// Same requirements as [`OffsetSlice::slice`], and the caller must have
    /// exclusive access to the range.
    pub unsafe fn slice_mut<'a>(self, base: *mut u8) -> &'a mut [T] {
        unsafe { std::slice::from_raw_parts_mut(self.offset.ptr(base), self.len) }
    }
}

impl<T> Copy for OffsetSlice<T> {}

impl<T> Clone for OffsetSlice<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Default for OffsetSlice<T> {
    fn default() -> Self {
        Self::new(Offset::default(), 0)
    }
}

impl<T> PartialEq for OffsetSlice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.offset == other.offset && self.len == other.len
    }
}

impl<T> Eq for OffsetSlice<T> {}

impl<T> std::fmt::Debug for OffsetSlice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffsetSlice")
            .field("offset", &self.offset)
            .field("len", &self.len)
            .finish()
    }
}

/// A buffer that is offset from some base pointer.
///
/// Offset-based structures use this as their initialization parameter so they
/// can know which segment of memory they own while initializing their offset
/// fields against the true base. All offsets are against that true base so
/// determining addresses never requires adding up intermediary offsets.
#[derive(Debug, Clone, Copy)]
pub struct OffsetBuf {
    /// Byte zero of the allocation.
    base: *mut u8,

    /// Offset from the true base where this data structure begins.
    offset: usize,
}

impl OffsetBuf {
    /// Initialize a zero-offset buffer from a base.
    pub const fn init(base: *mut u8) -> Self {
        Self::init_offset(base, 0)
    }

    /// Initialize from a base pointer and offset.
    pub const fn init_offset(base: *mut u8, offset: usize) -> Self {
        Self { base, offset }
    }

    /// The base address for the start of the data for the user of this buffer.
    ///
    /// Anything before this is not owned by the structure being initialized.
    pub const fn start(self) -> *mut u8 {
        self.base.wrapping_add(self.offset)
    }

    /// Return the true base pointer.
    pub const fn base(self) -> *mut u8 {
        self.base
    }

    /// Return the calculation for some child member of your struct.
    ///
    /// The offset is against the true base pointer so future callers can pass
    /// that in as the base.
    pub const fn member<T>(self, offset: usize) -> Offset<T> {
        Offset::new((self.offset + offset) as OffsetInt)
    }

    /// Add an offset to the current offset.
    #[allow(clippy::should_implement_trait)]
    pub const fn add(self, offset: usize) -> Self {
        Self {
            base: self.base,
            offset: self.offset + offset,
        }
    }

    /// Rebase the offset to zero by rebasing onto `start`.
    ///
    /// This is similar to [`OffsetBuf::add`], but all offsets are merged into
    /// the base pointer.
    pub const fn rebase(self, offset: usize) -> Self {
        Self {
            base: self.start().wrapping_add(offset),
            offset: 0,
        }
    }
}

/// Return the offset from some base pointer to an actual pointer.
pub fn get_offset<T>(base: *const u8, ptr: *const T) -> Offset<T> {
    let base = base as usize;
    let ptr = ptr as usize;
    assert!(ptr >= base);
    Offset::new((ptr - base) as OffsetInt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn offset_is_u32() {
        // This test exists so changes to the offset representation are
        // deliberate.
        assert_eq!(size_of::<Offset<u8>>(), 4);
        assert_eq!(size_of::<OffsetInt>(), 4);
    }

    #[test]
    fn offset_ptr_u8() {
        let offset: Offset<u8> = Offset::new(42);
        let mut buf = [0u8; 64];
        let base = buf.as_mut_ptr();
        let actual = unsafe { offset.ptr(base) };
        assert_eq!(actual as usize, base as usize + 42);
    }

    #[test]
    fn offset_ptr_structural() {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Widget {
            x: u32,
            y: u32,
        }

        let offset: Offset<Widget> = Offset::new((align_of::<Widget>() * 4) as u32);
        let mut widgets = [Widget { x: 0, y: 0 }; 16];
        let base = widgets.as_mut_ptr().cast::<u8>();
        let actual = unsafe { offset.ptr(base) };
        assert_eq!(actual as usize, base as usize + offset.offset as usize);
    }

    #[test]
    fn get_offset_bytes() {
        let widgets = *b"ABCD";
        let offset = get_offset(widgets.as_ptr(), &widgets[2]);
        assert_eq!(2u32, offset.offset);
    }

    #[test]
    fn get_offset_structs() {
        #[repr(C)]
        struct Widget {
            x: u32,
            y: u32,
        }

        let widgets = [
            Widget { x: 1, y: 2 },
            Widget { x: 3, y: 4 },
            Widget { x: 5, y: 6 },
            Widget { x: 7, y: 8 },
            Widget { x: 9, y: 10 },
        ];
        let offset = get_offset(widgets.as_ptr().cast(), &widgets[2]);
        assert_eq!(
            OffsetInt::from((size_of::<Widget>() * 2) as u32),
            offset.offset
        );
    }
}
