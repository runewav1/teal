//! A compressed terminal page which retains its resident virtual mapping.
//!
//! Terminal pages have two kinds of state: the large page backing memory and a
//! comparatively small page value containing offsets, dimensions, dirty state,
//! allocator metadata, and set counters. Not all of the latter state lives in
//! the backing memory, so preserving only the memory bytes is insufficient.
//! This wrapper preserves the complete page value instead.
//!
//! The resident memory is deliberately not freed by this type. The page list
//! keeps the virtual range allocated while asking the operating system to
//! discard its physical pages. Keeping the range has two useful properties:
//! the embedded page never contains a dangling pointer, and restoring the page
//! does not require a fallible allocation.
//!
//! The intended state transition is:
//!
//! 1. Create this value while the source page is resident.
//! 2. Ask the OS to decommit the source page's memory.
//! 3. Replace the page list node's resident state with this value.
//! 4. To restore, recommit the retained range and call [`Page::restore`].
//! 5. After committing the resident state, drop the compressed value to free
//!    the encoded bytes.
//!
//! If decommit is unavailable or fails, the caller should drop the compressed
//! candidate and leave the source page resident. This type does not perform
//! any virtual-memory operations itself.
//!
//! This is a port of `src/terminal/compress/Page.zig`. The concrete terminal
//! page type is supplied through the [`PageBuffer`] trait so this module can
//! be used before the full terminal page module exists.

use std::mem::size_of;

use super::lz4::{self, CompressError, DecompressError, HashTable};

/// The page operations required by [`Page`].
///
/// A page is copied shallowly when it is compressed. All page-internal offsets
/// must therefore remain valid when the same memory bytes are restored into
/// the same mapping.
pub trait PageBuffer {
    /// The backing memory storage.
    type Memory: AsRef<[u8]> + AsMut<[u8]>;

    /// Return the page's backing memory.
    fn memory(&self) -> &Self::Memory;

    /// Return the page's backing memory mutably.
    fn memory_mut(&mut self) -> &mut Self::Memory;

    /// Shallow-copy this page's metadata while aliasing the same backing
    /// memory mapping.
    ///
    /// This is the equivalent of the shallow page copy used by
    /// `Page.cloneBuf`: page internals use offsets, so the copy remains valid
    /// when the memory contents are restored at the same address.
    fn shallow_clone(&self) -> Self;

    /// Clone this page's metadata, adopting `memory` as its backing memory.
    ///
    /// The provided memory may be larger than the source page's memory. The
    /// implementation must use exactly the first `self.memory().len()` bytes
    /// as the page memory, matching the retained-mapping restore model.
    fn with_memory(&self, memory: Self::Memory) -> Self;
}

/// Complete page metadata together with the retained resident mapping.
///
/// The bytes in the page memory may have been discarded by the OS while this
/// value is in compressed state. They must not be read until [`Page::restore`]
/// has successfully decoded the page.
pub struct Page<P: PageBuffer> {
    /// The shallow page value whose memory is retained at its original
    /// address.
    page: P,

    /// Exact raw LZ4 block for the page memory.
    encoded: Box<[u8]>,
}

/// The size of the allocation context Ghostty stores in its compressed page.
///
/// Ghostty's compressed page keeps the allocator used for the encoded block,
/// so its representation overhead is a slice (two words) plus an allocator
/// (two words). Rust uses the global allocator implicitly, so [`Page`] only
/// stores a boxed slice. We still account for the allocator context here so
/// the compression break-even policy is semantically identical.
const ALLOCATOR_CONTEXT_SIZE: usize = 2 * size_of::<usize>();

/// Return the number of bytes [`Page<P>`] adds beyond the embedded page value.
const fn representation_overhead<P: PageBuffer>() -> usize {
    (size_of::<Page<P>>() - size_of::<P>()) + ALLOCATOR_CONTEXT_SIZE
}

/// Return the largest scratch buffer that can produce a useful compressed
/// representation for `raw_len` bytes.
///
/// This is deliberately smaller than the general LZ4 compression bound. The
/// compressed representation includes an additional slice compared to a
/// resident terminal page, so an encoded block which fills more than this
/// buffer cannot reduce resident memory. Limiting the output here lets a page
/// list borrow a standard page-pool item as scratch instead of retaining a
/// larger, compression-bound allocation.
///
/// Callers are expected to reuse the scratch memory when practical. The
/// scratch buffer and hash table are never retained by this type.
pub fn required_scratch<P: PageBuffer>(raw_len: usize) -> Result<usize, CompressError> {
    // Validate the codec's input limit before doing arithmetic based on the
    // raw size. The bound itself is intentionally not returned; see above.
    let _ = lz4::compress_bound(raw_len)?;

    let representation_overhead = representation_overhead::<P>();
    if raw_len <= representation_overhead {
        return Ok(0);
    }

    // The savings comparison is strict, so reserve one fewer byte than the
    // break-even encoded size.
    Ok(raw_len - representation_overhead - 1)
}

impl<P: PageBuffer> Page<P> {
    /// Return the largest scratch buffer that can produce a useful compressed
    /// representation for `raw_len` bytes.
    pub fn required_scratch(raw_len: usize) -> Result<usize, CompressError> {
        required_scratch::<P>(raw_len)
    }

    /// Create a compressed representation of `source`.
    ///
    /// `source` is not modified and continues to own its backing allocation.
    /// The scratch buffer must be at least
    /// [`required_scratch`](Self::required_scratch) bytes. It must not overlap
    /// the source memory. On success, the returned value aliases the source's
    /// resident mapping and owns only its exact-sized `encoded` allocation.
    ///
    /// Returns `None` if retaining the compressed representation would not use
    /// less memory than the resident representation. An
    /// [`CompressError::OutputTooSmall`] result from the codec also means the
    /// encoding crossed that break-even point and is therefore returned as
    /// `None`. This comparison includes the in-memory size of both
    /// representation structs but does not include allocator metadata or the
    /// retained virtual address range.
    pub fn init(
        source: &P,
        scratch: &mut [u8],
        table: &mut HashTable,
    ) -> Result<Option<Self>, CompressError> {
        let raw_len = source.memory().as_ref().len();
        let required = required_scratch::<P>(raw_len)?;
        if scratch.len() < required {
            return Err(CompressError::OutputTooSmall);
        }
        if required == 0 {
            return Ok(None);
        }

        let encoded_len =
            match lz4::compress(source.memory().as_ref(), &mut scratch[..required], table) {
                Ok(encoded_len) => encoded_len,
                // The scratch limit is the largest representation worth
                // retaining. Running out of room therefore means compression
                // cannot save memory, rather than that the caller failed to
                // provide the documented size.
                Err(CompressError::OutputTooSmall) => return Ok(None),
                Err(err) => return Err(err),
            };

        // `required_scratch` already accounts for the representation structs.
        // The retained virtual range contributes no resident bytes after the
        // page list decommits it.
        assert!(size_of::<Self>() + encoded_len < size_of::<P>() + raw_len);

        Ok(Some(Self {
            page: source.shallow_clone(),
            encoded: scratch[..encoded_len].to_vec().into_boxed_slice(),
        }))
    }

    /// Return the encoded block.
    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }

    /// Return the embedded page value.
    ///
    /// The page memory contents are not valid until [`restore`](Self::restore)
    /// succeeds.
    pub const fn page(&self) -> &P {
        &self.page
    }

    /// Restore the embedded terminal page into its retained resident mapping.
    ///
    /// The caller must recommit the page memory before calling this on
    /// platforms which require an explicit recommit operation. The compressed
    /// value remains valid whether decoding succeeds or fails, allowing the
    /// caller to retry or discard it. On success the returned page aliases the
    /// same resident mapping; it does not own a new allocation.
    pub fn restore(&mut self) -> Result<&P, DecompressError> {
        let page = &mut self.page;
        lz4::decompress(&self.encoded, page.memory_mut().as_mut())?;
        Ok(page)
    }

    /// Clone this page into caller-owned memory without restoring its
    /// mapping.
    ///
    /// `memory` must be at least as large as the retained page mapping.
    /// Decoding writes only to that buffer, so both the discarded contents of
    /// the page memory and this value's encoded representation remain
    /// unchanged. The returned page borrows or owns `memory` according to the
    /// [`PageBuffer::Memory`] type; the caller must keep it alive for the
    /// page's lifetime.
    pub fn clone_buf(&self, memory: P::Memory) -> Result<P, DecompressError> {
        let len = self.page.memory().as_ref().len();
        assert!(memory.as_ref().len() >= len);

        // Page internals are offsets into the backing buffer, so all metadata
        // can be copied verbatim when paired with an equally laid-out mapping.
        let mut result = self.page.with_memory(memory);
        lz4::decompress(&self.encoded, &mut result.memory_mut().as_mut()[..len])?;
        Ok(result)
    }
}

impl<P: PageBuffer> std::fmt::Debug for Page<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("encoded_len", &self.encoded.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::super::lz4;
    use super::*;

    /// Test-only memory handle which aliases a caller-owned buffer. The real
    /// page uses a retained virtual mapping for the same purpose.
    #[derive(Debug, Clone, Copy)]
    struct TestMemory {
        ptr: *mut u8,
        len: usize,
    }

    impl TestMemory {
        fn from_slice(memory: &mut [u8]) -> Self {
            Self {
                ptr: memory.as_mut_ptr(),
                len: memory.len(),
            }
        }
    }

    impl AsRef<[u8]> for TestMemory {
        fn as_ref(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    impl AsMut<[u8]> for TestMemory {
        fn as_mut(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    /// Minimal page shape used to exercise the representation wrapper. The
    /// `tag` field models metadata which lives outside the backing memory and
    /// therefore has to survive the shallow copy.
    #[derive(Debug, Clone, Copy)]
    struct TestPage {
        memory: TestMemory,
        size: (u16, u16),
        dirty: bool,
        tag: u64,
    }

    impl PageBuffer for TestPage {
        type Memory = TestMemory;

        fn memory(&self) -> &Self::Memory {
            &self.memory
        }

        fn memory_mut(&mut self) -> &mut Self::Memory {
            &mut self.memory
        }

        fn shallow_clone(&self) -> Self {
            *self
        }

        fn with_memory(&self, mut memory: Self::Memory) -> Self {
            assert!(memory.len >= self.memory.len);
            memory.len = self.memory.len;
            Self {
                memory,
                size: self.size,
                dirty: self.dirty,
                tag: self.tag,
            }
        }
    }

    fn compressible_memory(len: usize) -> Vec<u8> {
        let mut memory = vec![0u8; len];
        for i in 0..len / 8 {
            memory[i * 8] = b' ' + (i % 95) as u8;
            memory[i * 8 + 4] = ((i / 80) % 16) as u8;
        }
        memory
    }

    fn test_page(memory: &mut [u8]) -> TestPage {
        TestPage {
            memory: TestMemory::from_slice(memory),
            size: (10, 7),
            dirty: true,
            tag: 0x5A5A_1234,
        }
    }

    #[test]
    fn compressed_page_retained_mapping_round_trip() {
        let mut resident_memory = compressible_memory(64 * 1024);
        let expected = resident_memory.clone();
        let memory_ptr = resident_memory.as_mut_ptr();
        let memory_len = resident_memory.len();
        let resident = test_page(&mut resident_memory);

        let mut scratch =
            vec![0u8; Page::<TestPage>::required_scratch(resident_memory.len()).unwrap()];
        let mut table = [0u32; lz4::HASH_TABLE_SIZE];
        let mut compressed = Page::init(&resident, &mut scratch, &mut table)
            .unwrap()
            .unwrap();

        assert_eq!(memory_ptr, compressed.page.memory.ptr);
        assert_eq!(memory_len, compressed.page.memory.len);
        assert!(compressed.encoded.len() < resident_memory.len());
        let expected_encoded = compressed.encoded.to_vec();

        // Virtual-memory operations belong to the page list, so clearing the
        // contents models a successful decommit: none of the resident bytes
        // remain.
        resident_memory.fill(0);

        // A clone decodes into independent storage for read-only consumers
        // which must not change the compressed representation. In particular,
        // it does not recommit or overwrite the retained source mapping.
        let mut clone_memory = vec![0u8; resident_memory.len()];
        let clone_memory_handle = TestMemory::from_slice(&mut clone_memory);
        let cloned = compressed.clone_buf(clone_memory_handle).unwrap();
        assert_ne!(cloned.memory.ptr, memory_ptr);
        assert!(resident_memory.iter().all(|&byte| byte == 0));
        assert_eq!(&expected_encoded[..], compressed.encoded());
        assert_eq!(&expected[..], cloned.memory.as_ref());
        assert_eq!(resident.size, cloned.size);
        assert!(cloned.dirty);
        assert_eq!(resident.tag, cloned.tag);

        let restored = compressed.restore().unwrap();
        assert_eq!(memory_ptr, restored.memory.ptr);
        assert_eq!(memory_len, restored.memory.len);
        assert_eq!(&expected[..], restored.memory.as_ref());
        assert_eq!(resident.size, restored.size);
        assert!(restored.dirty);
        assert_eq!(resident.tag, restored.tag);
    }

    #[test]
    fn compressed_page_requires_the_maximum_useful_scratch() {
        let mut resident_memory = compressible_memory(64 * 1024);
        let expected = resident_memory.clone();
        let resident = test_page(&mut resident_memory);

        let required = Page::<TestPage>::required_scratch(resident_memory.len()).unwrap();
        assert_eq!(
            resident_memory.len()
                - (size_of::<Page<TestPage>>() - size_of::<TestPage>())
                - ALLOCATOR_CONTEXT_SIZE
                - 1,
            required
        );
        assert!(required < lz4::compress_bound(resident_memory.len()).unwrap());

        let mut scratch = vec![0u8; required - 1];
        let mut table = [0u32; lz4::HASH_TABLE_SIZE];

        assert_eq!(
            Err(CompressError::OutputTooSmall),
            Page::init(&resident, &mut scratch, &mut table).map(|_| ())
        );
        assert_eq!(expected, resident_memory);
    }

    #[test]
    fn compressed_page_rejects_a_representation_without_savings() {
        let mut resident_memory = compressible_memory(64 * 1024);
        let mut rng = 0x4C5A_3402u64;
        for byte in &mut resident_memory {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            *byte = rng as u8;
        }
        let resident = test_page(&mut resident_memory);

        let mut scratch =
            vec![0u8; Page::<TestPage>::required_scratch(resident_memory.len()).unwrap()];
        let mut table = [0u32; lz4::HASH_TABLE_SIZE];

        assert!(
            Page::init(&resident, &mut scratch, &mut table)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn compressed_page_can_retry_after_malformed_encoded_data() {
        let mut resident_memory = compressible_memory(64 * 1024);
        let expected = resident_memory.clone();
        let resident = test_page(&mut resident_memory);

        let mut scratch =
            vec![0u8; Page::<TestPage>::required_scratch(resident_memory.len()).unwrap()];
        let mut table = [0u32; lz4::HASH_TABLE_SIZE];
        let mut compressed = Page::init(&resident, &mut scratch, &mut table)
            .unwrap()
            .unwrap();

        let full_encoded = compressed.encoded.to_vec();
        compressed.encoded = vec![0xF0].into_boxed_slice();

        let mut clone_memory = vec![0u8; resident_memory.len()];
        let clone_memory_handle = TestMemory::from_slice(&mut clone_memory);
        assert_eq!(
            Err(DecompressError::TruncatedInput),
            compressed.clone_buf(clone_memory_handle).map(|_| ())
        );
        assert_eq!(
            Err(DecompressError::TruncatedInput),
            compressed.restore().map(|_| ())
        );

        compressed.encoded = full_encoded.into_boxed_slice();
        resident_memory.fill(0);
        let restored = compressed.restore().unwrap();
        assert_eq!(&expected[..], restored.memory.as_ref());
    }
}
