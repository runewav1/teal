//! Page-aligned, zero-filled backing memory for terminal pages.
//!
//! Ghostty allocates page memory directly from the OS (`mmap` with
//! `MAP_PRIVATE | MAP_ANONYMOUS` on POSIX, `VirtualAlloc` on Windows) because
//! the allocation sits on a performance-critical path and those calls
//! guarantee freshly zeroed pages.
//!
//! This port asks the global allocator for the same thing with
//! [`alloc_zeroed`]: a block of exactly `size` bytes aligned to `align` whose
//! contents are zero. That preserves the contract every page operation relies
//! on (page alignment, zero-filled memory, whole-block free) on every target
//! without platform FFI. It is slightly slower than a direct OS call for large
//! pages, so this module is the single place to add cfg-selected OS backends
//! later; [`crate::terminal::page::Page`] does not depend on how the memory is
//! obtained.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;

/// Allocator for page backing memory.
pub struct PageAlloc;

impl PageAlloc {
    /// Allocate `size` zero-filled bytes aligned to `align`.
    ///
    /// Returns `None` when the requested layout is invalid or the allocator
    /// cannot satisfy it.
    pub fn alloc(size: usize, align: usize) -> Option<NonNull<u8>> {
        // Pages are always a whole number of aligned units. Reject anything
        // else instead of rounding, so the free path can use the same size.
        if !align.is_power_of_two() || size == 0 || !size.is_multiple_of(align) {
            return None;
        }

        let layout = Layout::from_size_align(size, align).ok()?;
        // SAFETY: `layout` has a non-zero size because `size` is a multiple of
        // a power-of-two alignment and pages always have at least one row.
        let ptr = unsafe { alloc_zeroed(layout) };
        NonNull::new(ptr)
    }

    /// Free memory previously returned by [`PageAlloc::alloc`] with the same
    /// size and alignment.
    ///
    /// # Safety
    ///
    /// `ptr` must have come from [`PageAlloc::alloc`] with the same `size` and
    /// `align`, and it must not have been freed already.
    pub unsafe fn free(ptr: NonNull<u8>, size: usize, align: usize) {
        let layout = Layout::from_size_align(size, align).expect("invalid page layout");
        // SAFETY: guaranteed by the caller.
        unsafe { dealloc(ptr.as_ptr(), layout) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALIGN: usize = 4096;

    #[test]
    fn alloc_is_aligned_and_zeroed() {
        let size = ALIGN * 2;
        let ptr = PageAlloc::alloc(size, ALIGN).unwrap();
        assert_eq!(0, ptr.as_ptr() as usize % ALIGN);
        let bytes = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), size) };
        assert!(bytes.iter().all(|&b| b == 0));
        unsafe { PageAlloc::free(ptr, size, ALIGN) };
    }

    #[test]
    fn alloc_rejects_invalid_layouts() {
        // A zero-sized allocation is not a valid page.
        assert!(PageAlloc::alloc(0, ALIGN).is_none());

        // The size must be a whole number of pages.
        assert!(PageAlloc::alloc(ALIGN + 1, ALIGN).is_none());
    }
}
