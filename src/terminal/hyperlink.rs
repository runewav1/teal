//! Hyperlinks stored in terminal pages.
//!
//! This is a port of `src/terminal/hyperlink.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Hyperlink`] owns its strings with [`Vec`] instead of using an allocator,
//! so there is no `deinit`; dropping it releases the memory.

use std::mem::size_of;

use super::bitmap_allocator::AllocError;
use super::hash_map::AutoOffsetHashMap;
use super::page::{Cell, Page};
use super::ref_counted_set::{Context, Item, RefCountedSet};
use super::size::{Offset, OffsetInt, OffsetSlice, get_offset};
use super::wyhash::{AutoHash, Wyhash, hash_bytes, hash_enum_tag};

/// The unique identifier for a hyperlink.
///
/// This is at most the number of cells that can fit in a single terminal
/// page, since each cell can contain at most one hyperlink.
pub type Id = super::size::HyperlinkCountInt;

/// The mapping of cell offset to hyperlink ID.
///
/// A dedicated map is used instead of storing the ID in the cell, since it is
/// rare for a cell to have a hyperlink.
pub type Map = AutoOffsetHashMap<Offset<Cell>, Id, 80>;

/// The size of one hyperlink set item, used to derive the default hyperlink
/// capacity hint.
pub const SET_ITEM_SIZE: usize = size_of::<Item<PageEntry, Id, u16>>();

/// A fully decoded hyperlink that may or may not have its memory within a
/// page. The memory location depends on the context, so callers should check
/// with the source of the hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hyperlink {
    pub id: HyperlinkId,

    /// The URI of the hyperlink.
    pub uri: Vec<u8>,
}

/// The ID of a fully decoded hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperlinkId {
    /// An explicitly provided ID via the OSC8 sequence.
    Explicit(Vec<u8>),

    /// No ID was provided, so it is auto-generated from an incrementing
    /// counter attached to the screen.
    Implicit(u32),
}

impl Hyperlink {
    /// Duplicate this hyperlink.
    ///
    /// Zig allocates both strings with the given allocator and requires
    /// `deinit`; in Rust the clone owns its memory and is released on drop.
    pub fn dupe(&self) -> Hyperlink {
        self.clone()
    }
}

/// A hyperlink that has been committed to page memory.
///
/// While it represents a hyperlink, pointer chasing is still necessary to get
/// the fully realized ID and URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageEntry {
    pub id: PageEntryId,

    /// The URI in the page's string allocator.
    pub uri: OffsetSlice<u8>,
}

/// The ID of a page hyperlink entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageEntryId {
    /// An explicitly provided ID via the OSC8 sequence.
    Explicit(OffsetSlice<u8>),

    /// No ID was provided, so it is auto-generated from an incrementing
    /// counter attached to the screen.
    Implicit(OffsetInt),
}

impl PageEntry {
    /// Hash this entry using the page memory at `base`.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer of the page that owns the strings
    /// referenced by this entry.
    pub unsafe fn hash(&self, base: *mut u8) -> u64 {
        let mut hasher = Wyhash::init(0);

        // Zig's `PageEntry.Id` is `union(enum) { explicit, implicit }`, whose
        // inferred tag type is `u1`; `std.meta.activeTag` hashes as one byte.
        hash_enum_tag(
            &mut hasher,
            match self.id {
                PageEntryId::Explicit(_) => 0,
                PageEntryId::Implicit(_) => 1,
            },
        );

        match self.id {
            PageEntryId::Implicit(value) => value.auto_hash(&mut hasher),
            PageEntryId::Explicit(slice) => {
                let bytes = unsafe { slice.slice(base) };
                hash_bytes(&mut hasher, bytes);
            }
        }

        let uri = unsafe { self.uri.slice(base) };
        hash_bytes(&mut hasher, uri);
        hasher.finalize()
    }

    /// Return true if this entry equals `other`, whose strings live in the
    /// page memory at `other_base`.
    ///
    /// # Safety
    ///
    /// `self_base` and `other_base` must be the base pointers of the pages
    /// that own the strings referenced by each entry.
    pub unsafe fn eql(&self, self_base: *mut u8, other: &PageEntry, other_base: *mut u8) -> bool {
        match (&self.id, &other.id) {
            (PageEntryId::Implicit(a), PageEntryId::Implicit(b)) => {
                if a != b {
                    return false;
                }
            }
            (PageEntryId::Explicit(a), PageEntryId::Explicit(b)) => {
                let a = unsafe { a.slice(self_base) };
                let b = unsafe { b.slice(other_base) };
                if a != b {
                    return false;
                }
            }
            _ => return false,
        }

        let a = unsafe { self.uri.slice(self_base) };
        let b = unsafe { other.uri.slice(other_base) };
        a == b
    }

    /// Free the memory for this entry from its page.
    pub fn free(&self, page: &mut Page) {
        // SAFETY: `page` owns this entry's strings.
        unsafe { self.free_with(&mut page.string_alloc, page.memory) };
    }

    /// Free this entry's strings through an allocator pointer.
    ///
    /// Used by [`SetContext`], which receives the page's string allocator as a
    /// disjoint field pointer so it never has to materialize a second
    /// `&mut Page`.
    ///
    /// # Safety
    ///
    /// `alloc` must be the string allocator of the page at `base`, and the
    /// entry's slices must live in that page.
    unsafe fn free_with(&self, alloc: *mut super::page::StringAlloc, base: *mut u8) {
        match self.id {
            PageEntryId::Implicit(_) => {}
            PageEntryId::Explicit(slice) => {
                if slice.len > 0 {
                    let bytes = unsafe { slice.slice(base) };
                    unsafe { (*alloc).free(base, bytes) };
                }
            }
        }

        if self.uri.len > 0 {
            let bytes = unsafe { self.uri.slice(base) };
            unsafe { (*alloc).free(base, bytes) };
        }
    }

    /// Duplicate this entry from `self_page` into `dst_page`.
    ///
    /// The strings are copied into the destination page's string allocator.
    /// If the pages are the same, this is a shallow copy.
    pub fn dupe(&self, self_page: &Page, dst_page: &mut Page) -> Result<PageEntry, AllocError> {
        let mut copy = *self;

        if std::ptr::eq(self_page, dst_page as *const Page) {
            return Ok(copy);
        }

        // SAFETY: the URI lives in `self_page` and is copied into `dst_page`.
        let uri = unsafe { self.uri.slice(self_page.memory) };
        // SAFETY: `dst_page` owns its string allocator.
        copy.uri = unsafe { copy_string(dst_page, uri)? };

        match self.id {
            PageEntryId::Implicit(id) => {
                copy.id = PageEntryId::Implicit(id);
            }
            PageEntryId::Explicit(slice) => {
                // SAFETY: the explicit ID lives in `self_page`.
                let id = unsafe { slice.slice(self_page.memory) };
                match unsafe { copy_string(dst_page, id) } {
                    Ok(slice) => copy.id = PageEntryId::Explicit(slice),
                    Err(err) => {
                        unsafe { free_string(dst_page, copy.uri) };
                        return Err(err);
                    }
                }
            }
        }

        Ok(copy)
    }
}

/// Copy `bytes` into a page's string allocator.
///
/// # Safety
///
/// `dst_page` must own a live string allocator.
unsafe fn copy_string(dst_page: &mut Page, bytes: &[u8]) -> Result<OffsetSlice<u8>, AllocError> {
    if bytes.is_empty() {
        return Ok(OffsetSlice::default());
    }

    // SAFETY: the allocator was initialized over this page's memory.
    let buf = unsafe {
        dst_page
            .string_alloc
            .alloc::<u8>(dst_page.memory, bytes.len())?
    };
    buf.copy_from_slice(bytes);
    Ok(OffsetSlice::new(
        get_offset(dst_page.memory, buf.as_ptr()),
        buf.len(),
    ))
}

/// Free a string slice from a page.
///
/// # Safety
///
/// `slice` must have been allocated from `page`'s string allocator.
unsafe fn free_string(page: &mut Page, slice: OffsetSlice<u8>) {
    if slice.len == 0 {
        return;
    }

    let bytes = unsafe { slice.slice(page.memory) };
    unsafe { page.string_alloc.free(page.memory, bytes) };
}

/// The context for a page's hyperlink set.
///
/// The set holds the strings in `page`; lookups may come from a different
/// page via `src_page` (for example when cloning between pages).
#[derive(Debug, Clone, Copy, Default)]
pub struct SetContext {
    /// Base memory of the page that owns the strings for items in this set.
    pub memory: *mut u8,

    /// That page's string allocator, used to reclaim deleted entries.
    ///
    /// This is the page field itself rather than a `&mut Page` so the set can
    /// free a dead entry without creating a second mutable borrow of a page
    /// that its caller already holds.
    pub string_alloc: Option<*mut super::page::StringAlloc>,

    /// Base memory of the page that owns lookup values, e.g. for `add` or
    /// `lookup`, when it differs from the destination page.
    pub src_memory: Option<*mut u8>,
}

impl SetContext {
    fn src_base(&self) -> *mut u8 {
        let base = self.src_memory.unwrap_or(self.memory);
        assert!(!base.is_null(), "hyperlink set has no page context");
        base
    }

    fn dst_base(&self) -> *mut u8 {
        assert!(!self.memory.is_null(), "hyperlink set has no page context");
        self.memory
    }
}

impl Context<PageEntry> for SetContext {
    fn hash(&self, value: &PageEntry) -> u64 {
        unsafe { value.hash(self.src_base()) }
    }

    fn eql(&self, a: &PageEntry, b: &PageEntry) -> bool {
        unsafe { a.eql(self.src_base(), b, self.dst_base()) }
    }

    fn deleted(&self, value: &PageEntry) {
        if let Some(alloc) = self.string_alloc {
            // SAFETY: callers build the context from the page's own allocator
            // field, and the set operation does not otherwise touch it.
            unsafe { value.free_with(alloc, self.memory) };
        }
    }
}

/// The set of hyperlinks for a page.
///
/// This is reference counted so that many cells can share the same hyperlink
/// without duplicating the data.
pub type Set = RefCountedSet<PageEntry, Id, super::size::CellCountInt, SetContext>;
