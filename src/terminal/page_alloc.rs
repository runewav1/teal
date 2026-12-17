//! Page-aligned, zero-filled backing memory for terminal pages.
//!
//! Ghostty allocates page memory directly from the OS (`mmap` with
//! `MAP_PRIVATE | MAP_ANONYMOUS` on POSIX, `VirtualAlloc` on Windows) because
//! the allocation sits on a performance-critical path and those calls
//! guarantee freshly zeroed pages.
//!
//! On Windows each allocation owns its reservation so compressed pages can
//! release their commit charge without changing addresses. Other platforms
//! use page-aligned blocks from the global allocator.

use std::alloc::Layout;
use std::ptr::NonNull;

/// Allocator for page backing memory.
pub struct PageAlloc;

impl PageAlloc {
    /// Whether a successful discard/restore cycle supplies fresh zeros.
    /// Windows decommits, Linux/Android use MADV_DONTNEED, and FreeBSD
    /// replaces the mapping. Darwin's reusable pages can retain old bytes.
    pub(crate) const RESTORES_ZEROED: bool = cfg!(any(
        test,
        windows,
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd"
    ));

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
        backing::alloc(layout)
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
        unsafe { backing::free(ptr, layout) };
    }

    /// Release the backing for an encoded page, keeping its address reserved.
    ///
    /// # Safety
    ///
    /// `ptr` must own a writable `PageAlloc` allocation of at least `len`
    /// whole pages. After success, the caller may only free or restore the
    /// backing, until restoration makes its bytes writable again.
    pub(crate) unsafe fn discard(ptr: NonNull<u8>, len: usize) -> bool {
        unsafe { backing::discard(ptr, len) }
    }

    /// Make previously discarded backing writable. The caller initializes
    /// its contents before using it again.
    ///
    /// # Safety
    ///
    /// `ptr` and `len` must describe the same discarded range as above.
    pub(crate) unsafe fn restore(ptr: NonNull<u8>, len: usize) -> bool {
        unsafe { backing::restore(ptr, len) }
    }
}

#[cfg(all(windows, not(test)))]
mod backing {
    use std::alloc::Layout;
    use std::ffi::c_void;
    use std::ptr::{self, NonNull};

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_DECOMMIT: u32 = 0x4000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 4;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
        fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    }

    pub(super) fn alloc(layout: Layout) -> Option<NonNull<u8>> {
        let ptr = NonNull::new(unsafe {
            VirtualAlloc(
                ptr::null_mut(),
                layout.size(),
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        })?
        .cast::<u8>();
        if !ptr.as_ptr().addr().is_multiple_of(layout.align()) {
            unsafe { free(ptr, layout) };
            return None;
        }
        Some(ptr)
    }

    pub(super) unsafe fn free(ptr: NonNull<u8>, _layout: Layout) {
        let released = unsafe { VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE) };
        debug_assert_ne!(released, 0);
    }

    pub(super) unsafe fn discard(ptr: NonNull<u8>, len: usize) -> bool {
        unsafe { VirtualFree(ptr.as_ptr().cast(), len, MEM_DECOMMIT) != 0 }
    }

    pub(super) unsafe fn restore(ptr: NonNull<u8>, len: usize) -> bool {
        !unsafe { VirtualAlloc(ptr.as_ptr().cast(), len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    }
}

#[cfg(any(not(windows), test))]
mod backing {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::ptr::NonNull;

    use crate::terminal::mem;

    pub(super) fn alloc(layout: Layout) -> Option<NonNull<u8>> {
        NonNull::new(unsafe { alloc_zeroed(layout) })
    }

    pub(super) unsafe fn free(ptr: NonNull<u8>, layout: Layout) {
        unsafe { dealloc(ptr.as_ptr(), layout) };
    }

    pub(super) unsafe fn discard(ptr: NonNull<u8>, len: usize) -> bool {
        let bytes = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) };
        mem::decommit(mem::DecommitMode::Strict, bytes, len)
    }

    pub(super) unsafe fn restore(ptr: NonNull<u8>, len: usize) -> bool {
        let bytes = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) };
        mem::recommit(bytes);
        true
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
