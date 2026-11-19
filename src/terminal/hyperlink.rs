//! Hyperlinks stored in terminal pages.
//!
//! This is a port of `src/terminal/hyperlink.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Hyperlink`] owns its strings with [`Vec`] instead of using an allocator,
//! so there is no `deinit`; dropping it releases the memory.
//!
//! Hashing uses the deterministic [`std::collections::hash_map::DefaultHasher`]
//! rather than Wyhash, matching the `hash_map` module. Equality is unchanged.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;

use super::hash_map::AutoOffsetHashMap;
use super::page::{Cell, Page};
use super::ref_counted_set::{Context, Item, RefCountedSet};
use super::size::{Offset, OffsetInt, OffsetSlice};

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
        let mut hasher = DefaultHasher::new();

        match self.id {
            PageEntryId::Implicit(value) => {
                0u8.hash(&mut hasher);
                value.hash(&mut hasher);
            }
            PageEntryId::Explicit(slice) => {
                1u8.hash(&mut hasher);
                unsafe { slice.slice(base) }.hash(&mut hasher);
            }
        }

        unsafe { self.uri.slice(base) }.hash(&mut hasher);
        hasher.finish()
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
        match self.id {
            PageEntryId::Implicit(_) => {}
            PageEntryId::Explicit(slice) => {
                if slice.len > 0 {
                    let bytes = unsafe { slice.slice(page.memory) };
                    unsafe { page.string_alloc.free(page.memory, bytes) };
                }
            }
        }

        if self.uri.len > 0 {
            let bytes = unsafe { self.uri.slice(page.memory) };
            unsafe { page.string_alloc.free(page.memory, bytes) };
        }
    }
}

/// The context for a page's hyperlink set.
///
/// The set holds the strings in `page`; lookups may come from a different
/// page via `src_page` (for example when cloning between pages).
#[derive(Debug, Clone, Copy, Default)]
pub struct SetContext {
    /// The page that holds the strings for items in this set.
    pub page: Option<*mut Page>,

    /// The page that holds the strings for values looked up with, e.g. `add`
    /// or `lookup`, if different from the destination page.
    pub src_page: Option<*const Page>,
}

impl SetContext {
    fn page_memory(&self) -> *mut u8 {
        let page = self.page.expect("hyperlink set has no page");
        unsafe { (*page).memory }
    }

    fn src_base(&self) -> *mut u8 {
        match self.src_page {
            Some(page) => unsafe { (*page).memory },
            None => self.page_memory(),
        }
    }

    fn dst_base(&self) -> *mut u8 {
        self.page_memory()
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
        if let Some(page) = self.page {
            unsafe { value.free(&mut *page) };
        }
    }
}

/// The set of hyperlinks for a page.
///
/// This is reference counted so that many cells can share the same hyperlink
/// without duplicating the data.
pub type Set = RefCountedSet<PageEntry, Id, super::size::CellCountInt, SetContext>;
