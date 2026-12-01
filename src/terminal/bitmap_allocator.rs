//! A bitmap allocator backed by offsets into a movable buffer.
//!
//! The chunk size determines the size of each chunk in bytes. This is the
//! minimum distributed unit of memory. For example, if you request a 1-byte
//! allocation, you use a chunk of `CHUNK_SIZE` bytes. Likewise, if the chunk
//! size is 4 and you request 5 bytes, you use 2 chunks.
//!
//! The allocator is susceptible to fragmentation. If you allocate and free
//! memory in a way that leaves small holes, you may not be able to allocate
//! large chunks even if there is enough free memory in aggregate. To avoid
//! fragmentation, use a chunk size large enough to cover most allocations.
//!
//! This is a port of `src/terminal/bitmap_allocator.zig`.

use std::mem::{align_of, size_of, size_of_val};

use super::size::{Offset, OffsetBuf};

/// Errors returned by the bitmap allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    /// There is no span large enough for the request.
    OutOfMemory,
}

/// Layout for one [`BitmapAllocator`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub total_size: usize,
    pub bitmap_count: usize,
    pub bitmap_start: usize,
    pub chunks_start: usize,
}

/// A relatively naive bitmap allocator that uses memory offsets against a
/// fixed backing buffer so the backing buffer can be moved without updating
/// pointers.
///
/// A zero bit means the chunk is free and a one bit means it is used, so an
/// all-zero bitmap is a fully free allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmapAllocator<const CHUNK_SIZE: usize> {
    /// The bitmap of available chunks.
    pub bitmap: Offset<u64>,

    /// Number of 64-bit words in the bitmap.
    pub bitmap_count: usize,

    /// Lowest bitmap word index that may contain a free bit. Words below it
    /// are fully allocated, so allocation scans can start here.
    pub search_start: usize,

    /// The contiguous buffer of chunks.
    pub chunks: Offset<u8>,
}

impl<const CHUNK_SIZE: usize> BitmapAllocator<CHUNK_SIZE> {
    /// Alignment of the backing allocation.
    pub const BASE_ALIGN: usize = align_of::<u64>();

    /// Number of chunks represented by one bitmap word.
    pub const BITMAP_BIT_SIZE: usize = u64::BITS as usize;

    /// Initialize the allocator map with a given buffer and memory layout.
    ///
    /// # Safety
    ///
    /// `buf` must point to a live allocation containing at least
    /// `l.total_size` initialized bytes, and the region at
    /// `l.bitmap_start` must be writable.
    pub unsafe fn init(buf: OffsetBuf, l: Layout) -> Self {
        assert!(CHUNK_SIZE.is_power_of_two());
        assert!((buf.start() as usize).is_multiple_of(Self::BASE_ALIGN));

        // Clear the bitmaps to note that all chunks are free.
        let bitmap = buf.member::<u64>(l.bitmap_start);
        let bitmaps =
            unsafe { std::slice::from_raw_parts_mut(bitmap.ptr(buf.base()), l.bitmap_count) };
        bitmaps.fill(0);

        unsafe { Self::init_assume_zeroed(buf, l) }
    }

    /// Initialize the allocator over memory the caller guarantees is already
    /// zero-filled.
    ///
    /// This writes nothing to the buffer: an all-zero bitmap already marks
    /// every chunk as free. Subsequent allocator operations are unsafe if the
    /// bitmap region is not zero.
    ///
    /// # Safety
    ///
    /// `buf` must point to a live allocation containing at least
    /// `l.total_size` initialized bytes, and the bitmap region must be zero.
    pub unsafe fn init_assume_zeroed(buf: OffsetBuf, l: Layout) -> Self {
        assert!(CHUNK_SIZE.is_power_of_two());
        assert!((buf.start() as usize).is_multiple_of(Self::BASE_ALIGN));

        Self {
            bitmap: buf.member(l.bitmap_start),
            bitmap_count: l.bitmap_count,
            search_start: 0,
            chunks: buf.member(l.chunks_start),
        }
    }

    /// Return the number of bytes required to allocate `n` values of type `T`.
    ///
    /// This accounts for the chunk-size alignment used by the allocator.
    pub fn bytes_required<T>(n: usize) -> usize {
        assert!(CHUNK_SIZE.is_power_of_two());
        align_forward(size_of::<T>() * n, CHUNK_SIZE)
    }

    /// Allocate `n` values of type `T`.
    ///
    /// Returns [`AllocError::OutOfMemory`] if there is not enough space in the
    /// backing buffer.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation and must
    /// remain valid for the lifetime of the returned slice. The caller must
    /// not create overlapping mutable references to allocated chunks.
    pub unsafe fn alloc<'a, T>(
        &mut self,
        base: *mut u8,
        n: usize,
    ) -> Result<&'a mut [T], AllocError> {
        assert!(CHUNK_SIZE.is_power_of_two());
        // We don't handle alignment yet; we require all types to be properly
        // aligned by the chunk size.
        assert!(CHUNK_SIZE.is_multiple_of(align_of::<T>()));
        assert!(n > 0);

        let byte_count = size_of::<T>()
            .checked_mul(n)
            .ok_or(AllocError::OutOfMemory)?;
        let chunk_count = byte_count.div_ceil(CHUNK_SIZE);

        // Find the index of the free chunk. This also marks it as used.
        // Words below `search_start` have no free bits, so no free span can
        // start in or cross them and it is safe to skip them.
        let bitmaps =
            unsafe { std::slice::from_raw_parts_mut(self.bitmap.ptr(base), self.bitmap_count) };
        let start = self.search_start.min(self.bitmap_count);
        let rel =
            find_free_chunks(&mut bitmaps[start..], chunk_count).ok_or(AllocError::OutOfMemory)?;
        let idx = start * Self::BITMAP_BIT_SIZE + rel;

        // Advance past any words the allocation just filled so the next scan
        // starts at the first word with a free bit.
        let mut new_start = start;
        while new_start < self.bitmap_count && bitmaps[new_start] == u64::MAX {
            new_start += 1;
        }
        self.search_start = new_start;

        let chunks = unsafe { self.chunks.ptr(base) };
        let ptr = unsafe { chunks.add(idx * CHUNK_SIZE) }.cast::<T>();
        assert!((ptr as usize).is_multiple_of(align_of::<T>()));

        Ok(unsafe { std::slice::from_raw_parts_mut(ptr, n) })
    }

    /// Free a slice previously returned by [`alloc`](Self::alloc).
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation and `slice`
    /// must have been allocated by this allocator with the same `CHUNK_SIZE`.
    pub unsafe fn free<T>(&mut self, base: *mut u8, slice: &[T]) {
        assert!(!slice.is_empty());

        // Convert the typed slice to bytes so we can determine its chunk
        // count.
        let aligned_len = align_forward(size_of_val(slice), CHUNK_SIZE);
        let chunk_count = aligned_len / CHUNK_SIZE;

        // From the pointer, calculate the exact chunk index.
        let chunks = unsafe { self.chunks.ptr(base) };
        let chunk_idx = (slice.as_ptr() as usize - chunks as usize) / CHUNK_SIZE;
        assert!((slice.as_ptr() as usize - chunks as usize).is_multiple_of(CHUNK_SIZE));

        // The freed word gains free bits, so scans must not skip it.
        self.search_start = self.search_start.min(chunk_idx / Self::BITMAP_BIT_SIZE);

        let bitmaps =
            unsafe { std::slice::from_raw_parts_mut(self.bitmap.ptr(base), self.bitmap_count) };

        // Current bitmap index and number of chunks left to free.
        let mut i = chunk_idx / Self::BITMAP_BIT_SIZE;
        let mut rem = chunk_count;

        // Mark any bits in the starting bitmap that need to be marked.
        {
            let bit = chunk_idx % Self::BITMAP_BIT_SIZE;
            let bits = rem.min(Self::BITMAP_BIT_SIZE - bit);
            let mask = (u64::MAX >> (Self::BITMAP_BIT_SIZE - bits)) << bit;
            bitmaps[i] &= !mask;
            rem -= bits;
        }

        // Mark any full bitmaps worth of bits that need to be marked.
        i += 1;
        while rem > Self::BITMAP_BIT_SIZE {
            bitmaps[i] = 0;
            rem -= Self::BITMAP_BIT_SIZE;
            i += 1;
        }

        // Mark any bits at the start of this last bitmap if it needs it.
        if rem > 0 {
            bitmaps[i] &= !(u64::MAX >> (Self::BITMAP_BIT_SIZE - rem));
        }
    }

    /// Return the total capacity in bytes.
    pub const fn capacity_bytes(&self) -> usize {
        self.bitmap_count * Self::BITMAP_BIT_SIZE * CHUNK_SIZE
    }

    /// Return the number of bytes currently in use.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn used_bytes(&self, base: *mut u8) -> usize {
        let bitmaps =
            unsafe { std::slice::from_raw_parts(self.bitmap.ptr(base), self.bitmap_count) };
        let used_chunks: usize = bitmaps
            .iter()
            .map(|bitmap| bitmap.count_ones() as usize)
            .sum();
        used_chunks * CHUNK_SIZE
    }

    /// Return the layout for the given capacity.
    ///
    /// The capacity is in bytes, not chunks. It is rounded up to the nearest
    /// chunk size and bitmap size so everything is perfectly divisible.
    pub fn layout(cap: usize) -> Layout {
        assert!(CHUNK_SIZE.is_power_of_two());

        // Align the capacity forward so we always have a full chunk at the
        // end.
        let aligned_cap = align_forward(cap, CHUNK_SIZE);

        // One bitmap per 64 chunks. Align the chunk count forward so bitmaps
        // are full and there is no partial-bitmap case.
        let chunk_count = aligned_cap / CHUNK_SIZE;
        let aligned_chunk_count = align_forward(chunk_count, 64);
        let bitmap_count = aligned_chunk_count / 64;

        let bitmap_start = 0;
        let bitmap_end = size_of::<u64>() * bitmap_count;
        let chunks_start = align_forward(bitmap_end, align_of::<u8>());

        // The chunks region must be exactly the bytes addressable by the
        // bitmaps: one chunk per bit of every bitmap. Anything more is
        // unreachable waste, while anything less would let `alloc` hand out
        // memory beyond the region since `init` marks every bit as free.
        let chunks_end = chunks_start + aligned_chunk_count * CHUNK_SIZE;
        let total_size = chunks_end;

        Layout {
            total_size,
            bitmap_count,
            bitmap_start,
            chunks_start,
        }
    }

    /// Return whether every chunk covered by `slice` is marked allocated.
    #[cfg(test)]
    fn is_allocated<T>(&self, base: *mut u8, slice: &[T]) -> bool {
        let aligned_len = align_forward(size_of_val(slice), CHUNK_SIZE);
        let chunk_count = aligned_len / CHUNK_SIZE;

        let chunks = unsafe { self.chunks.ptr(base) };
        let chunk_idx = (slice.as_ptr() as usize - chunks as usize) / CHUNK_SIZE;

        let bitmaps =
            unsafe { std::slice::from_raw_parts(self.bitmap.ptr(base), self.bitmap_count) };

        for i in chunk_idx..chunk_idx + chunk_count {
            let bitmap = i / Self::BITMAP_BIT_SIZE;
            let bit = i % Self::BITMAP_BIT_SIZE;
            if bitmaps[bitmap] & (1u64 << bit) == 0 {
                return false;
            }
        }

        true
    }
}

/// Find `n` sequential free chunks in the given bitmaps and return the index of
/// the first chunk. This also updates the bitmap to mark the chunks as used.
fn find_free_chunks(bitmaps: &mut [u64], n: usize) -> Option<usize> {
    // Large chunks require special handling.
    if n > 64 {
        let mut i = 0usize;
        'search: while i < bitmaps.len() {
            // Number of chunks available at the end of this bitmap.
            let prefix = bitmaps[i].leading_zeros() as usize;

            // If there are no chunks available at the end of this bitmap,
            // we can't start in it.
            if prefix == 0 {
                i += 1;
                continue;
            }

            // Starting position if we find the span we need here.
            let start_bitmap = i;
            let start_bit = 64 - prefix;

            // Remaining number of sequential free chunks needed.
            let mut rem = n - prefix;

            i += 1;
            while rem > 64 {
                // We ran out of bitmaps, so there is no sufficiently large
                // gap.
                if i >= bitmaps.len() {
                    return None;
                }

                // There's more than 64 remaining chunks and this bitmap has
                // content, so try starting again with this bitmap.
                if bitmaps[i] != 0 {
                    continue 'search;
                }

                // This bitmap is completely free.
                rem -= 64;
                i += 1;
            }

            // The next bitmap must exist and have enough free chunks at its
            // start for the remaining span.
            if i >= bitmaps.len() {
                return None;
            }
            if (bitmaps[i].trailing_zeros() as usize) < rem {
                continue;
            }

            let suffix = (n - prefix) % 64;

            // Found it. Mark everything between start and end as used.
            bitmaps[start_bitmap] |= u64::MAX >> start_bit << start_bit;
            let full_bitmaps = (n - prefix - suffix) / 64;
            for bitmap in bitmaps[start_bitmap + 1..][..full_bitmaps].iter_mut() {
                *bitmap = u64::MAX;
            }
            if suffix > 0 {
                bitmaps[i] |= u64::MAX >> (64 - suffix);
            }

            return Some(start_bitmap * 64 + start_bit);
        }

        return None;
    }

    for (idx, bitmap) in bitmaps.iter_mut().enumerate() {
        // Shift the bitmap to find `n` sequential free chunks. Work on the
        // inverted word so free chunks are 1 bits.
        let free = !*bitmap;
        let mut shifted = free;
        for i in 1..n {
            shifted &= free >> i;
        }

        // Zero means no matches.
        if shifted == 0 {
            continue;
        }

        let bit = shifted.trailing_zeros() as usize;
        let mask = (u64::MAX >> (64 - n)) << bit;
        *bitmap |= mask;

        return Some(idx * 64 + bit);
    }

    None
}

fn align_forward(value: usize, alignment: usize) -> usize {
    debug_assert!(alignment.is_power_of_two());
    (value + alignment - 1) & !(alignment - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Allocate an aligned backing buffer for a layout. `total_size` is always
    /// a multiple of the bitmap word alignment.
    fn test_buffer(layout: Layout) -> Vec<u64> {
        assert_eq!(layout.total_size % align_of::<u64>(), 0);
        vec![0u64; layout.total_size / align_of::<u64>()]
    }

    fn bitmaps<'a>(base: *mut u8, count: usize) -> &'a [u64] {
        unsafe { std::slice::from_raw_parts(base as *const u64, count) }
    }

    #[test]
    fn find_free_chunks_single_found() {
        let mut bitmaps =
            [0b01111111_11111111_11111111_11111111_11111111_11111111_11110001_11111111u64];
        let idx = find_free_chunks(&mut bitmaps, 2).unwrap();
        assert_eq!(9, idx);
        assert_eq!(
            0b01111111_11111111_11111111_11111111_11111111_11111111_11110111_11111111,
            bitmaps[0]
        );
    }

    #[test]
    fn find_free_chunks_single_not_found() {
        let mut bitmaps =
            [0b01111000_11111111_11111111_11111111_11111111_11111111_11111111_11111111u64];
        assert_eq!(None, find_free_chunks(&mut bitmaps, 4));
    }

    #[test]
    fn find_free_chunks_multiple_found() {
        let mut bitmaps = [
            0b01111000_11111111_11111111_11111111_11111111_11111111_11111111_10001111u64,
            0b01111111_11000001_11111111_11111111_11111111_11111111_11000001_11111111,
        ];
        let idx = find_free_chunks(&mut bitmaps, 4).unwrap();
        assert_eq!(73, idx);
        assert_eq!(
            0b01111111_11000001_11111111_11111111_11111111_11111111_11011111_11111111,
            bitmaps[1]
        );
    }

    #[test]
    fn find_free_chunks_exactly_64_chunks() {
        let mut bitmaps = [0u64];
        let idx = find_free_chunks(&mut bitmaps, 64).unwrap();
        assert_eq!(u64::MAX, bitmaps[0]);
        assert_eq!(0, idx);
    }

    #[test]
    fn find_free_chunks_larger_than_64_chunks() {
        let mut bitmaps = [0u64, 0u64];
        let idx = find_free_chunks(&mut bitmaps, 65).unwrap();
        assert_eq!(u64::MAX, bitmaps[0]);
        assert_eq!(1, bitmaps[1]);
        assert_eq!(0, idx);
    }

    #[test]
    fn find_free_chunks_larger_than_64_chunks_not_at_beginning() {
        let mut bitmaps = [
            0b00000000_11111111_11111111_11111111_11111111_11111111_11111111_11111111u64,
            0u64,
            0u64,
        ];
        let idx = find_free_chunks(&mut bitmaps, 65).unwrap();
        assert_eq!(u64::MAX, bitmaps[0]);
        assert_eq!(
            0b00000001_11111111_11111111_11111111_11111111_11111111_11111111_11111111,
            bitmaps[1]
        );
        assert_eq!(0, bitmaps[2]);
        assert_eq!(56, idx);
    }

    #[test]
    fn find_free_chunks_larger_than_64_chunks_exact() {
        let mut bitmaps = [0u64, 0u64];
        let idx = find_free_chunks(&mut bitmaps, 128).unwrap();
        assert_eq!(u64::MAX, bitmaps[0]);
        assert_eq!(u64::MAX, bitmaps[1]);
        assert_eq!(0, idx);
    }

    #[test]
    fn bitmap_allocator_layout() {
        type Alloc = BitmapAllocator<4>;
        let layout = Alloc::layout(64 * 4);
        assert_eq!(1, layout.bitmap_count);
    }

    fn check_layout_chunks_region<const CHUNK: usize>() {
        type Alloc<const C: usize> = BitmapAllocator<C>;
        for cap in [1, CHUNK, CHUNK + 1, 48, 64, 512, 1024, 2048, 8192, 8193] {
            let layout = Alloc::<CHUNK>::layout(cap);
            let chunks_size = layout.total_size - layout.chunks_start;

            assert_eq!(
                layout.bitmap_count * Alloc::<CHUNK>::BITMAP_BIT_SIZE * CHUNK,
                chunks_size
            );
            assert!(chunks_size >= cap);
        }
    }

    #[test]
    fn bitmap_allocator_layout_chunks_region_matches_bitmap_addressable_bytes() {
        check_layout_chunks_region::<1>();
        check_layout_chunks_region::<2>();
        check_layout_chunks_region::<4>();
        check_layout_chunks_region::<16>();
        check_layout_chunks_region::<32>();
    }

    #[test]
    fn bitmap_allocator_layout_small_capacity_cannot_alloc_out_of_bounds() {
        type Alloc = BitmapAllocator<16>;
        let cap = 48;
        let layout = Alloc::layout(cap);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let base_int = base as usize;
        let end_int = base_int + layout.total_size;
        let mut count = 0usize;
        while let Ok(slice) = unsafe { bm.alloc::<u8>(base, 16) } {
            let ptr = slice.as_ptr() as usize;
            assert!(ptr >= base_int);
            assert!(ptr + slice.len() <= end_int);
            slice.fill(0xAA);
            count += 1;
        }

        assert_eq!(Alloc::BITMAP_BIT_SIZE, count);
    }

    #[test]
    fn bitmap_allocator_alloc_sequentially() {
        type Alloc = BitmapAllocator<4>;
        let layout = Alloc::layout(64);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let ptr = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
        ptr[0] = b'A';

        let ptr2 = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
        assert_ne!(ptr.as_ptr(), ptr2.as_ptr());
        assert_eq!(ptr.as_ptr() as usize + 4, ptr2.as_ptr() as usize);

        // Capture the address before freeing: the reference is invalidated if
        // a later allocation reuses the chunk.
        let ptr_addr = ptr.as_ptr();
        unsafe { bm.free(base, ptr) };
        let ptr3 = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
        assert_eq!(ptr_addr, ptr3.as_ptr());
    }

    #[test]
    fn bitmap_allocator_alloc_non_byte() {
        type Alloc = BitmapAllocator<4>;
        let layout = Alloc::layout(128);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let ptr = unsafe { bm.alloc::<u32>(base, 1).unwrap() };
        ptr[0] = u32::from(b'A');

        let ptr2 = unsafe { bm.alloc::<u32>(base, 1).unwrap() };
        assert_ne!(ptr.as_ptr(), ptr2.as_ptr());
        assert_eq!(ptr.as_ptr() as usize + 4, ptr2.as_ptr() as usize);

        let ptr_addr = ptr.as_ptr();
        unsafe { bm.free(base, ptr) };
        let ptr3 = unsafe { bm.alloc::<u32>(base, 1).unwrap() };
        assert_eq!(ptr_addr, ptr3.as_ptr());
    }

    #[test]
    fn bitmap_allocator_alloc_non_byte_multi_chunk() {
        type Alloc = BitmapAllocator<16>;
        let layout = Alloc::layout(128);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let ptr = unsafe { bm.alloc::<u32>(base, 6).unwrap() };
        assert_eq!(6, ptr.len());
        ptr.fill(u32::from(b'A'));

        let ptr2 = unsafe { bm.alloc::<u32>(base, 1).unwrap() };
        assert_ne!(ptr.as_ptr(), ptr2.as_ptr());
        assert_eq!(
            ptr.as_ptr() as usize + (size_of::<u32>() * 4 * 2),
            ptr2.as_ptr() as usize
        );

        let ptr_addr = ptr.as_ptr();
        unsafe { bm.free(base, ptr) };
        let ptr3 = unsafe { bm.alloc::<u32>(base, 1).unwrap() };
        assert_eq!(ptr_addr, ptr3.as_ptr());
    }

    #[test]
    fn bitmap_allocator_alloc_large() {
        type Alloc = BitmapAllocator<2>;
        let layout = Alloc::layout(256);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let ptr = unsafe { bm.alloc::<u8>(base, 129).unwrap() };
        ptr[0] = b'A';
        unsafe { bm.free(base, ptr) };
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_one_bitmap() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let slice = unsafe { bm.alloc::<u8>(base, Alloc::BITMAP_BIT_SIZE).unwrap() };
        assert_eq!(Alloc::BITMAP_BIT_SIZE, slice.len());
        slice.fill(0x11);

        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));

        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_search_hint_skips_full_words() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };
        assert_eq!(0, bm.search_start);

        let mut first = None;
        for i in 0..Alloc::BITMAP_BIT_SIZE {
            let slice = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
            if i == 0 {
                first = Some(slice);
            }
        }
        let first = first.unwrap();

        assert_eq!(1, bm.search_start);

        let next = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
        assert_eq!(
            first.as_ptr() as usize + Alloc::BITMAP_BIT_SIZE,
            next.as_ptr() as usize
        );

        let first_addr = first.as_ptr();
        unsafe { bm.free(base, first) };
        assert_eq!(0, bm.search_start);
        let again = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
        assert_eq!(first_addr, again.as_ptr());
    }

    #[test]
    fn bitmap_allocator_search_hint_does_not_skip_partial_words() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 2);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let mut first = None;
        for i in 0..Alloc::BITMAP_BIT_SIZE - 4 {
            let slice = unsafe { bm.alloc::<u8>(base, 1).unwrap() };
            if i == 0 {
                first = Some(slice);
            }
        }
        let first = first.unwrap();

        let big = unsafe { bm.alloc::<u8>(base, 8).unwrap() };
        assert_eq!(
            first.as_ptr() as usize + Alloc::BITMAP_BIT_SIZE,
            big.as_ptr() as usize
        );
        assert_eq!(0, bm.search_start);

        let small = unsafe { bm.alloc::<u8>(base, 4).unwrap() };
        assert_eq!(
            first.as_ptr() as usize + Alloc::BITMAP_BIT_SIZE - 4,
            small.as_ptr() as usize
        );
        assert_eq!(1, bm.search_start);
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_half_bitmap() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let slice = unsafe { bm.alloc::<u8>(base, Alloc::BITMAP_BIT_SIZE / 2).unwrap() };
        assert_eq!(Alloc::BITMAP_BIT_SIZE / 2, slice.len());
        slice.fill(0x11);

        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_two_half_bitmaps() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let slice = unsafe { bm.alloc::<u8>(base, Alloc::BITMAP_BIT_SIZE / 2).unwrap() };
        slice.fill(0x11);

        let slice2 = unsafe { bm.alloc::<u8>(base, Alloc::BITMAP_BIT_SIZE / 2).unwrap() };
        slice2.fill(0x22);

        assert!(bm.is_allocated(base, slice2));
        unsafe { bm.free(base, slice2) };
        assert!(!bm.is_allocated(base, slice2));
        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_1_5_bitmaps() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let n = 3 * Alloc::BITMAP_BIT_SIZE / 2;
        let slice = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        assert_eq!(n, slice.len());
        slice.fill(0x11);

        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_two_1_5_bitmaps() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let n = 3 * Alloc::BITMAP_BIT_SIZE / 2;
        let slice = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice.fill(0x11);

        let slice2 = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice2.fill(0x22);

        assert!(bm.is_allocated(base, slice2));
        unsafe { bm.free(base, slice2) };
        assert!(!bm.is_allocated(base, slice2));
        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_1_5_bitmaps_offset_by_0_75() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let first = 3 * Alloc::BITMAP_BIT_SIZE / 4;
        let slice = unsafe { bm.alloc::<u8>(base, first).unwrap() };
        slice.fill(0x11);

        let second = 3 * Alloc::BITMAP_BIT_SIZE / 2;
        let slice2 = unsafe { bm.alloc::<u8>(base, second).unwrap() };
        slice2.fill(0x22);

        assert!(bm.is_allocated(base, slice2));
        unsafe { bm.free(base, slice2) };
        assert!(!bm.is_allocated(base, slice2));
        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_three_0_75_bitmaps() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 3);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let n = 3 * Alloc::BITMAP_BIT_SIZE / 4;
        let slice = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice.fill(0x11);
        let slice2 = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice2.fill(0x22);
        let slice3 = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice3.fill(0x33);

        assert!(bm.is_allocated(base, slice2));
        unsafe { bm.free(base, slice2) };
        assert!(!bm.is_allocated(base, slice2));
        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert!(bm.is_allocated(base, slice3));
        unsafe { bm.free(base, slice3) };
        assert!(!bm.is_allocated(base, slice3));
        assert_eq!(&[0u64; 3][..], bitmaps(base, 3));
    }

    #[test]
    fn bitmap_allocator_alloc_and_free_two_1_5_bitmaps_offset_0_75() {
        type Alloc = BitmapAllocator<1>;
        let layout = Alloc::layout(Alloc::BITMAP_BIT_SIZE * 4);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut bm = unsafe { Alloc::init(OffsetBuf::init(base), layout) };

        let first = 3 * Alloc::BITMAP_BIT_SIZE / 4;
        let slice = unsafe { bm.alloc::<u8>(base, first).unwrap() };
        slice.fill(0x11);

        let n = 3 * Alloc::BITMAP_BIT_SIZE / 2;
        let slice2 = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice2.fill(0x22);
        let slice3 = unsafe { bm.alloc::<u8>(base, n).unwrap() };
        slice3.fill(0x33);

        assert!(bm.is_allocated(base, slice2));
        unsafe { bm.free(base, slice2) };
        assert!(!bm.is_allocated(base, slice2));
        assert!(bm.is_allocated(base, slice));
        unsafe { bm.free(base, slice) };
        assert!(!bm.is_allocated(base, slice));
        assert!(bm.is_allocated(base, slice3));
        unsafe { bm.free(base, slice3) };
        assert!(!bm.is_allocated(base, slice3));
        assert_eq!(&[0u64; 4][..], bitmaps(base, 4));
    }

    #[test]
    fn bitmap_allocator_bytes_required() {
        type Alloc16 = BitmapAllocator<16>;
        assert_eq!(16, Alloc16::bytes_required::<u8>(1));
        assert_eq!(16, Alloc16::bytes_required::<u8>(16));
        assert_eq!(32, Alloc16::bytes_required::<u8>(17));
        assert_eq!(16, Alloc16::bytes_required::<u32>(1));
        assert_eq!(16, Alloc16::bytes_required::<u32>(4));
        assert_eq!(32, Alloc16::bytes_required::<u32>(5));
        assert_eq!(32, Alloc16::bytes_required::<u32>(6));

        type Alloc4 = BitmapAllocator<4>;
        assert_eq!(4, Alloc4::bytes_required::<u8>(1));
        assert_eq!(4, Alloc4::bytes_required::<u8>(4));
        assert_eq!(8, Alloc4::bytes_required::<u8>(5));
        assert_eq!(4, Alloc4::bytes_required::<u32>(1));
        assert_eq!(8, Alloc4::bytes_required::<u32>(2));

        type Alloc32 = BitmapAllocator<32>;
        assert_eq!(32, Alloc32::bytes_required::<u8>(1));
        assert_eq!(32, Alloc32::bytes_required::<u8>(32));
        assert_eq!(64, Alloc32::bytes_required::<u8>(33));
    }
}
