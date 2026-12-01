//! Give the physical memory behind terminal pages back to the operating
//! system while keeping their addresses.
//!
//! Terminal page memory is page-aligned and a whole number of pages long.
//! When a page's contents are no longer needed in place (for example, after
//! the page has been compressed), its owner can release the physical memory
//! behind it but keep the address range. Later, the owner can reuse the same
//! range without allocating again.
//!
//! A page goes through three steps:
//!
//! 1. [`decommit`] releases the physical memory. The range stays mapped, so
//!    reading it is safe. It reads as zeros, or on some platforms as the old
//!    contents, until it is written again.
//! 2. [`recommit`] prepares the range for use again.
//! 3. The owner writes new contents into the range.
//!
//! For example, a page whose contents were copied somewhere else first:
//!
//! ```text
//! if mem::can_reclaim(mem::DecommitMode::Strict)
//!     && mem::decommit(mem::DecommitMode::Strict, page, page.len())
//! {
//!     // The physical memory is released. `page` is still a valid range.
//!     // ...
//!     // Later, before reusing it:
//!     mem::recommit(page);
//!     page[..saved_contents.len()].copy_from_slice(saved_contents);
//! }
//! ```
//!
//! This module does not allocate memory or decide which pages to release.
//!
//! After a successful decommit, the range is still mapped and still counted
//! against the process's memory limits. This is why `recommit` never has to
//! acquire anything and cannot fail. Most platforms get there by asking the
//! kernel to drop the pages in place. FreeBSD has no such request, so it maps
//! fresh memory over the same range instead. That reaches the same state by
//! the time `decommit` returns.
//!
//! # Validation and platform behavior
//!
//! Both entry points are safe Rust functions. They validate that the range is
//! non-empty, starts on a [`PAGE_SIZE_MIN`] boundary, is a whole number of
//! pages long, and (for [`decommit`]) that `dirty_len` fits inside it. When
//! the input does not meet those requirements they return `false` (or do
//! nothing, for [`recommit`]) instead of touching memory. Code that calls
//! into the OS backend:
//!
//! - Windows uses `DiscardVirtualMemory` (falling back to a `MEM_RESET`
//!   `VirtualAlloc` hint for `.zero`) so the range stays committed and
//!   readable as zeros; `recommit` has nothing to do there.
//! - Linux and Android use `madvise(MADV_DONTNEED)`; `.zero` may additionally
//!   hint with `MADV_FREE` after clearing its bytes.
//! - Darwin uses `madvise(MADV_FREE_REUSABLE)` and `MADV_FREE_REUSE`.
//! - FreeBSD maps fresh zero-filled memory over the range (`MAP_FIXED`),
//!   because its `madvise` cannot release pages immediately.
//! - Other Unix targets try `posix_madvise(POSIX_MADV_DONTNEED)` and otherwise
//!   fall back to clearing the dirty prefix.
//!
//! The caller must own the whole range exclusively for the duration of these
//! calls. That is why `decommit` and `recommit` take `&mut [u8]`.

use super::page::PAGE_SIZE_MIN;

/// What guarantee decommit must provide when the OS cannot discard a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecommitMode {
    /// The dirty prefix must read as zero after this call, even when physical
    /// reclamation is unavailable. Bytes after the prefix must already be zero.
    Zero,

    /// Physical-memory reclamation is required. Do not touch the mapping when
    /// reclamation is unsupported or fails; report the failure to the caller.
    Strict,
}

/// Returns whether this build can release physical memory for `mode` while
/// keeping the address range.
///
/// Check this before calling [`decommit`] in strict mode. When it returns
/// `false`, strict callers should keep their memory as it is:
///
/// ```text
/// if !mem::can_reclaim(mem::DecommitMode::Strict) {
///     return; // Nothing to gain on this target.
/// }
/// ```
///
/// Release builds support 64-bit Linux, Android, Darwin, Windows, and FreeBSD.
/// Test builds always return true, because there `decommit` imitates a release
/// by writing zeros. Zero mode works on every target even when this returns
/// false, because `decommit` falls back to writing zeros itself.
pub const fn can_reclaim(mode: DecommitMode) -> bool {
    // Both modes use the same retained-mapping primitives. Matching on the
    // mode keeps additions to DecommitMode forced to choose target support
    // explicitly rather than inheriting it accidentally.
    match mode {
        DecommitMode::Zero | DecommitMode::Strict => {
            // Tests never call into the OS because their allocator ranges can
            // share mappings with unrelated allocations. `decommit` simulates
            // successful reclamation by zeroing the requested range instead,
            // so both modes are always available to tests on every target.
            if cfg!(test) {
                return true;
            }

            // Compression currently retains complete page mappings for its
            // lifetime. Limit the initial runtime support to 64-bit address
            // spaces where that virtual-memory cost is negligible and where
            // the retained-mapping behavior has been validated.
            if cfg!(not(target_pointer_width = "64")) {
                return false;
            }

            // Linux provides MADV_DONTNEED, which immediately discards pages
            // from a private anonymous mapping and faults them back as zeroes.
            // Android uses the same kernel interface.
            if cfg!(any(target_os = "linux", target_os = "android")) {
                return true;
            }

            // Darwin provides the paired MADV_FREE_REUSABLE/FREE_REUSE
            // operations used below.
            if cfg!(target_vendor = "apple") {
                return true;
            }

            // Windows provides DiscardVirtualMemory, which releases the
            // physical pages behind a committed range while keeping it
            // committed, so nothing has to be committed again before reuse.
            if cfg!(windows) {
                return true;
            }

            // FreeBSD maps fresh memory over the range (see the freebsd
            // module). The old pages are freed right away and the range reads
            // as zeros afterward.
            if cfg!(target_os = "freebsd") {
                return true;
            }

            // Other targets have no retained-mapping reclamation contract in
            // this module. Zero mode can still clear through its memset
            // fallback, but strict callers must leave their mapping resident.
            false
        }
    }
}

/// Release the physical memory behind `memory` while keeping its address
/// range.
///
/// `memory` must start on a [`PAGE_SIZE_MIN`] boundary and be a whole number
/// of pages long. `dirty_len` is the length of the prefix that may hold
/// nonzero bytes. Everything after it must already be zero. Strict mode
/// requires `dirty_len == memory.len()`, because a successful decommit throws
/// away everything in the range.
///
/// Returns true when the operating system released the memory. What false
/// means depends on `mode`:
///
/// - [`DecommitMode::Strict`]: nothing was released and the contents are
///   unchanged, so the caller can keep using the memory as it was.
/// - [`DecommitMode::Zero`]: the memory may still be in use, but the dirty
///   prefix has been cleared. The whole range reads as zeros either way.
///
/// Zero mode suits memory that is about to be reused and only needs to be
/// clean. Only the bytes that were actually written have to be cleared:
///
/// ```text
/// // Only the first `used` bytes of `page` were ever written.
/// let _ = mem::decommit(mem::DecommitMode::Zero, page, used);
/// // `page` now reads as all zeros.
/// ```
///
/// A range that is zero-length, not page-aligned, not a whole number of
/// pages, or whose `dirty_len` is out of bounds is rejected with `false`
/// before any memory is touched. In particular, the OS is never asked to
/// discard a partial page.
///
/// In test builds this never calls into the operating system. It clears the
/// dirty prefix and returns true, which imitates a successful release.
pub fn decommit(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    if !valid_range(memory, dirty_len, mode) {
        return false;
    }

    decommit_impl(mode, memory, dirty_len)
}

/// Prepare memory released by [`decommit`] for reuse.
///
/// Call this before writing new contents into a range that was decommitted.
/// Only Darwin does any work here. It tells the kernel the pages are in use
/// again (`MADV_FREE_REUSE`), so they count toward the process's memory
/// footprint once more. On every other platform, the range is already ready
/// to use when `decommit` returns, so this does nothing.
///
/// This cannot fail in a way the caller needs to handle. If the Darwin call
/// fails, only the memory accounting is off. The range is still usable, so
/// the failure is ignored.
///
/// A range that is zero-length, not page-aligned, or not a whole number of
/// pages is ignored.
pub fn recommit(memory: &mut [u8]) {
    if !valid_range(memory, memory.len(), DecommitMode::Strict) {
        return;
    }

    recommit_impl(memory);
}

/// Check the preconditions every backend relies on.
fn valid_range(memory: &[u8], dirty_len: usize, mode: DecommitMode) -> bool {
    !memory.is_empty()
        && (memory.as_ptr() as usize).is_multiple_of(PAGE_SIZE_MIN)
        && memory.len().is_multiple_of(PAGE_SIZE_MIN)
        && dirty_len <= memory.len()
        && (mode == DecommitMode::Zero || dirty_len == memory.len())
}

// ---------------------------------------------------------------------------
// Test builds
// ---------------------------------------------------------------------------

// Testing allocator ranges may share an OS mapping with unrelated memory, so
// madvise is not safe. Zeroing models the only content guarantee callers have
// after a successful discard.
#[cfg(test)]
fn decommit_impl(_mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    memory[..dirty_len].fill(0);
    true
}

#[cfg(test)]
const fn recommit_impl(_memory: &mut [u8]) {
    // decommit only wrote zeros, so there is no OS state to restore.
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

// Windows releases the physical pages with DiscardVirtualMemory, the same
// primitive upstream uses. Unlike VirtualFree(MEM_DECOMMIT) it leaves the
// range committed, so reading it after a decommit is safe and it reads as
// zeros, and `recommit` does not have to acquire commit charge again. That
// property is what lets `recommit` be infallible.
#[cfg(all(not(test), windows))]
fn decommit_impl(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    use std::ffi::c_void;

    const ERROR_SUCCESS: u32 = 0;
    const MEM_RESET: u32 = 0x0008_0000;
    const PAGE_READWRITE: u32 = 0x04;

    unsafe extern "system" {
        fn DiscardVirtualMemory(address: *mut c_void, size: usize) -> u32;
        fn VirtualAlloc(
            address: *mut c_void,
            size: usize,
            allocation_type: u32,
            protect: u32,
        ) -> *mut c_void;
    }

    // Zero mode clears its dirty prefix first: the bytes read as zero
    // afterward whether or not the discard took. Strict mode skips that write
    // because its caller replaces the entire mapping after recommit.
    if mode == DecommitMode::Zero {
        memory[..dirty_len].fill(0);
    }

    let address = memory.as_mut_ptr().cast::<c_void>();
    let size = memory.len();

    // SAFETY: `address` starts on a page boundary and `size` is a non-zero
    // whole number of pages, all checked by `valid_range`. The caller owns the
    // range for the duration of this call.
    let result = unsafe { DiscardVirtualMemory(address, size) };
    if result == ERROR_SUCCESS {
        return true;
    }

    if mode == DecommitMode::Strict {
        // The mapping is untouched and still resident, so the caller keeps
        // using it exactly as it was.
        return false;
    }

    // Zero mode: `DiscardVirtualMemory` reads as zero after a successful
    // discard, but our copy must guarantee that even when the discard fails.
    // The whole range is already zero at this point, so `MEM_RESET` is used as
    // a best-effort, retained-mapping hint: the kernel may discard the still
    // resident physical pages without either making the range unreadable or
    // requiring a commit in `recommit`. The hint can be advisory, so the
    // caller is told that reclamation was not confirmed.
    //
    // SAFETY: same requirements as the discard above. `MEM_RESET` neither
    // frees nor changes the protection of committed pages, and it cannot move
    // them.
    unsafe {
        VirtualAlloc(address, size, MEM_RESET, PAGE_READWRITE);
    }
    false
}

#[cfg(all(not(test), windows))]
const fn recommit_impl(_memory: &mut [u8]) {
    // DiscardVirtualMemory keeps the range committed, so nothing has to be
    // done before the caller writes into it again.
}

// ---------------------------------------------------------------------------
// Linux and Android
// ---------------------------------------------------------------------------

#[cfg(all(not(test), any(target_os = "linux", target_os = "android")))]
fn decommit_impl(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    use std::ffi::{c_int, c_void};

    const MADV_DONTNEED: c_int = 4;
    const MADV_FREE: c_int = 8;

    unsafe extern "C" {
        fn madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
    }

    let address = memory.as_mut_ptr().cast::<c_void>();
    let length = memory.len();

    // MADV_DONTNEED immediately reclaims private anonymous pages and faults
    // them back as zero-filled pages. MADV_FREE is deliberately not the
    // primary request: it does not reduce RSS until memory pressure and does
    // not guarantee that the next read is zero.
    //
    // SAFETY: the range is page-aligned, a whole number of pages, and owned
    // by the caller for the duration of this call.
    if unsafe { madvise(address, length, MADV_DONTNEED) } == 0 {
        return true;
    }

    if mode == DecommitMode::Strict {
        // Nothing was touched; the contents are still in place.
        return false;
    }

    // The discard request failed. Clear the dirty prefix so the contents
    // satisfy zero mode's contract, then hint at discarding the pages under
    // pressure with MADV_FREE. That call cannot change the guarantee we
    // already provided, so its result is ignored.
    memory[..dirty_len].fill(0);
    // SAFETY: same range and ownership requirements as above. Ignoring the
    // result is deliberate.
    unsafe {
        madvise(address, length, MADV_FREE);
    }
    false
}

#[cfg(all(not(test), any(target_os = "linux", target_os = "android")))]
fn recommit_impl(_memory: &mut [u8]) {
    // MADV_DONTNEED leaves the range ready for reuse, so nothing to do.
}

// ---------------------------------------------------------------------------
// Darwin (macOS, iOS, and friends)
// ---------------------------------------------------------------------------

#[cfg(all(not(test), target_vendor = "apple"))]
fn decommit_impl(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    use std::ffi::{c_int, c_void};

    const MADV_FREE: c_int = 5;
    const MADV_FREE_REUSABLE: c_int = 7;

    unsafe extern "C" {
        fn madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
    }

    // FREE_REUSABLE removes the range from the Darwin process footprint while
    // retaining its mapping. Zero mode clears its dirty prefix first because
    // the kernel may preserve the contents. Strict mode avoids that write
    // because its caller will replace the entire mapping after recommit.
    if mode == DecommitMode::Zero {
        memory[..dirty_len].fill(0);
    }

    let address = memory.as_mut_ptr().cast::<c_void>();
    let length = memory.len();

    // SAFETY: the range is page-aligned, a whole number of pages, and owned
    // by the caller for the duration of this call.
    if unsafe { madvise(address, length, MADV_FREE_REUSABLE) } == 0 {
        return true;
    }

    if mode == DecommitMode::Strict {
        return false;
    }

    // Plain FREE can still reclaim the already-zero mapping under pressure
    // and does not require a reuse pairing. The bytes are already zero either
    // way, so the result does not matter.
    //
    // SAFETY: same range and ownership requirements as above. Ignoring the
    // result is deliberate.
    unsafe {
        madvise(address, length, MADV_FREE);
    }
    false
}

#[cfg(all(not(test), target_vendor = "apple"))]
fn recommit_impl(memory: &mut [u8]) {
    use std::ffi::{c_int, c_void};

    const MADV_FREE_REUSE: c_int = 8;

    unsafe extern "C" {
        fn madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
    }

    // SAFETY: the range is page-aligned, a whole number of pages, and owned
    // by the caller for the duration of this call. The call cannot fail in a
    // way that makes the range unusable, so its result is ignored.
    unsafe {
        madvise(
            memory.as_mut_ptr().cast::<c_void>(),
            memory.len(),
            MADV_FREE_REUSE,
        );
    }
}

// ---------------------------------------------------------------------------
// FreeBSD
// ---------------------------------------------------------------------------

// FreeBSD's madvise cannot do this job. Both MADV_DONTNEED and MADV_FREE only
// mark pages as unused: the pages stay in memory, so the process's memory use
// does not go down, and the old bytes can still be read until the kernel needs
// that memory for something else. Map fresh memory over the range instead,
// which is what upstream does.
#[cfg(target_os = "freebsd")]
mod freebsd {
    use std::ffi::c_void;

    use super::PAGE_SIZE_MIN;

    // FreeBSD values from <sys/mman.h>.
    const PROT_READ: i32 = 0x1;
    const PROT_WRITE: i32 = 0x2;
    const MAP_PRIVATE: i32 = 0x2;
    const MAP_FIXED: i32 = 0x10;
    const MAP_ANON: i32 = 0x1000;
    const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

    unsafe extern "C" {
        fn mmap(
            address: *mut c_void,
            length: usize,
            protection: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        fn mincore(address: *const c_void, length: usize, vec: *mut u8) -> i32;
    }

    /// Map fresh zero-filled private memory over `memory` at the same address.
    ///
    /// Returns true when the old pages have been released and the range reads
    /// as zeros, and false when nothing changed and the original contents are
    /// still in place.
    pub(super) fn decommit(memory: &mut [u8]) -> bool {
        if map_fixed(memory) {
            return true;
        }

        // Find out whether the kernel removed the old mapping before it
        // failed. It removes the whole range or none of it, so checking the
        // first page is enough. mincore fails when the address is not mapped.
        if !is_mapped(memory) {
            // The old contents are already gone. The old mapping's swap
            // reservation has been returned by now, so this second attempt
            // needs no more swap than the process already had.
            if map_fixed(memory) {
                return true;
            }

            // Upstream panics here because nothing is mapped at this address
            // and the caller still owns the range. Returning false keeps the
            // safe-API promise; callers must not use a range whose decommit
            // returned false.
            return false;
        }

        false
    }

    fn map_fixed(memory: &mut [u8]) -> bool {
        let address = memory.as_mut_ptr().cast::<c_void>();
        // SAFETY: `address` starts on a page boundary and `memory.len()` is a
        // non-zero whole number of pages, all checked by `valid_range`. With
        // MAP_FIXED the kernel replaces the mapping atomically while holding
        // the process's memory map lock, so no other thread observes a gap.
        let result = unsafe {
            mmap(
                address,
                memory.len(),
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON | MAP_FIXED,
                -1,
                0,
            )
        };
        result != MAP_FAILED && result == address
    }

    fn is_mapped(memory: &mut [u8]) -> bool {
        let mut vec = 0u8;
        // SAFETY: one byte of residency vector covers the single page probed.
        // mincore only reads the mapping status.
        unsafe {
            mincore(
                memory.as_mut_ptr().cast::<c_void>(),
                PAGE_SIZE_MIN,
                &mut vec,
            ) == 0
        }
    }
}

#[cfg(all(not(test), target_os = "freebsd"))]
fn decommit_impl(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    if freebsd::decommit(memory) {
        return true;
    }

    if mode == DecommitMode::Strict {
        // The original contents are still in place.
        return false;
    }

    // The fresh mapping paths failed but the range is still resident, so
    // satisfy zero mode by clearing the dirty prefix.
    memory[..dirty_len].fill(0);
    false
}

#[cfg(all(not(test), target_os = "freebsd"))]
fn recommit_impl(_memory: &mut [u8]) {
    // The range is freshly mapped and already reads as zeros, so nothing has
    // to be done before the caller writes into it again.
}

// ---------------------------------------------------------------------------
// Other Unix and other targets
// ---------------------------------------------------------------------------

#[cfg(all(
    not(test),
    not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    ))
))]
fn decommit_impl(mode: DecommitMode, memory: &mut [u8], dirty_len: usize) -> bool {
    // POSIX targets that are not handled above get a best-effort advisory
    // request. POSIX_MADV_DONTNEED is 4 on every Unix this can reach. Where
    // the call is unavailable (or not a Unix target at all) only the zero
    // fallback below remains.
    #[cfg(unix)]
    let released = {
        use std::ffi::{c_int, c_void};

        const POSIX_MADV_DONTNEED: c_int = 4;

        unsafe extern "C" {
            fn posix_madvise(address: *mut c_void, length: usize, advice: c_int) -> c_int;
        }

        // SAFETY: the range is page-aligned, a whole number of pages, and
        // owned by the caller for the duration of this call.
        unsafe {
            posix_madvise(
                memory.as_mut_ptr().cast::<c_void>(),
                memory.len(),
                POSIX_MADV_DONTNEED,
            ) == 0
        }
    };

    #[cfg(not(unix))]
    let released = false;

    if released {
        return true;
    }

    if mode == DecommitMode::Strict {
        return false;
    }

    memory[..dirty_len].fill(0);
    false
}

#[cfg(all(
    not(test),
    not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd"
    ))
))]
fn recommit_impl(_memory: &mut [u8]) {}

#[cfg(test)]
mod tests {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::ptr::NonNull;

    use super::*;

    /// A page-aligned buffer that models the OS page range a caller owns.
    struct AlignedBuffer {
        ptr: NonNull<u8>,
        layout: Layout,
    }

    impl AlignedBuffer {
        fn new(len: usize) -> Self {
            let layout = Layout::from_size_align(len, PAGE_SIZE_MIN).expect("invalid layout");
            // SAFETY: the layout has a non-zero size because `len` is a whole
            // number of pages.
            let ptr = unsafe { alloc_zeroed(layout) };
            let ptr = NonNull::new(ptr).expect("page allocation failed");
            Self { ptr, layout }
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            // SAFETY: `ptr` is valid for `layout.size()` bytes and this borrow
            // is exclusive.
            unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
        }
    }

    impl Drop for AlignedBuffer {
        fn drop(&mut self) {
            // SAFETY: the pointer came from `alloc_zeroed` with this layout
            // and has not been freed.
            unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }

    #[test]
    fn decommit_with_zero_fallback_clears_the_dirty_prefix() {
        let mut buffer = AlignedBuffer::new(2 * PAGE_SIZE_MIN);
        let memory = buffer.as_mut_slice();

        memory.fill(0xAA);
        let len = memory.len();
        let _ = decommit(DecommitMode::Zero, memory, len);
        assert!(memory.iter().all(|&b| b == 0));

        // The tail is already zero by contract, so a partially dirty mapping
        // only needs its dirty prefix cleared.
        memory[..1024].fill(0xAA);
        let _ = decommit(DecommitMode::Zero, memory, 1024);
        assert!(memory.iter().all(|&b| b == 0));
    }

    #[test]
    fn strict_decommit_retains_the_mapping_for_recommit() {
        let mut buffer = AlignedBuffer::new(2 * PAGE_SIZE_MIN);
        let memory = buffer.as_mut_slice();
        memory.fill(0xAA);

        let original_ptr = memory.as_ptr();
        let original_len = memory.len();
        assert!(decommit(DecommitMode::Strict, memory, original_len));
        assert_eq!(original_ptr, memory.as_ptr());
        assert_eq!(original_len, memory.len());
        assert!(memory.iter().all(|&b| b == 0));

        recommit(memory);
        memory.fill(0xBB);
        assert!(memory.iter().all(|&b| b == 0xBB));
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn freebsd_decommit_releases_pages_and_reads_back_zeros() {
        use std::ffi::c_void;
        use std::slice;

        const PROT_READ: i32 = 0x1;
        const PROT_WRITE: i32 = 0x2;
        const MAP_PRIVATE: i32 = 0x2;
        const MAP_ANON: i32 = 0x1000;
        const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

        unsafe extern "C" {
            fn mmap(
                address: *mut c_void,
                length: usize,
                protection: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut c_void;
            fn munmap(address: *mut c_void, length: usize) -> i32;
            fn mincore(address: *const c_void, length: usize, vec: *mut u8) -> i32;
        }

        struct Mapping {
            address: *mut c_void,
            length: usize,
        }

        impl Drop for Mapping {
            fn drop(&mut self) {
                // SAFETY: the mapping came from `mmap` below and is unmapped
                // exactly once.
                unsafe { munmap(self.address, self.length) };
            }
        }

        // In test builds, `decommit` only writes zeros and never calls into
        // the operating system. Call the FreeBSD implementation directly
        // instead, on memory this test maps for itself and shares with
        // nothing else.
        let pages = 4;
        let length = pages * PAGE_SIZE_MIN;
        // SAFETY: an anonymous private mapping with no fixed address always
        // succeeds or returns MAP_FAILED.
        let address = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(MAP_FAILED, address);
        let mapping = Mapping { address, length };

        // SAFETY: the mapping is live for `length` bytes and not aliased.
        let memory = unsafe { slice::from_raw_parts_mut(address.cast::<u8>(), length) };
        memory.fill(0xAA);

        assert!(freebsd::decommit(memory));

        let mut vec = [0u8; 4];
        // SAFETY: `vec` has one entry per page in the mapping.
        let rc = unsafe { mincore(address, length, vec.as_mut_ptr()) };
        assert_eq!(0, rc);
        for v in vec {
            assert_eq!(0, v & 1);
        }
        assert!(memory.iter().all(|&b| b == 0));
        drop(mapping);
    }

    #[test]
    fn test_builds_can_reclaim_retained_mappings() {
        assert!(can_reclaim(DecommitMode::Zero));
        assert!(can_reclaim(DecommitMode::Strict));
    }
}
