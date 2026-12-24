//! Maintains a linked list of pages to make up a terminal screen and
//! provides higher level operations on top of those pages.
//!
//! This is a port of `src/terminal/PageList.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty uses an intrusive doubly linked list of heap pointers. This port
//!   stores nodes in a slot arena owned by [`MemoryPool`] and links them by
//!   [`NodeId`] index. Observable ordering, serials, pooling, and compression
//!   behavior are preserved, but pointer identity is replaced by stable slot
//!   identity.
//! - Tracked pins live in a slab and are referenced by [`PinId`]. A [`Pin`]
//!   itself is a plain value that names a node and coordinate, so methods
//!   which need page memory take the owning [`PageList`] (for example
//!   [`PageList::pin_row_and_cell`]). This is the Rust equivalent of Zig's
//!   `Pin.rowAndCell`.
//! - `std.AutoArrayHashMap` tracked-pin storage is replaced by an insertion
//!   ordered `Vec<PinId>` plus slot storage. `AutoHashMap` remaps become
//!   [`std::collections::HashMap`].
//! - `simd`/`fastmem` helpers become scalar standard-library loops and
//!   `slice::rotate_left`.
//! - The page pool retains up to `PAGE_PREHEAT` idle standard allocations,
//!   either zeroed or discarded, without keeping their old page layouts.
//! - Compression stores the moved page value plus the encoded block directly.
//!   This preserves the retained mapping and infallible restoration contract;
//!   the codec and break-even policy mirror `compress/page.zig`.
//! - [`PreservedPage`] borrows a resident node by [`NodeId`] and owns a decoded
//!   page for compressed nodes. Zig's borrowed pointer is recovered through
//!   [`PreservedPage::page`].
//! - `highlightSemanticContent` is ported as
//!   [`PageList::highlight_semantic_content`]. It takes `&mut self` because
//!   cell access may restore a compressed page; upstream takes `*const` and
//!   restores through the node internally.
//! - Column reflow is implemented for `resize` with `reflow = true` and a
//!   column change, including wrapped rows, wide cells/spacer heads, style,
//!   grapheme, hyperlink, kitty-placeholder, and semantic-prompt metadata.
//! - The `diagram` debug renderer is not ported.
//! - C ABI types (`Scrollbar::C`, `cval`) are out of scope.
//!
//! Upstream tests which depend on allocation-failure tripwires, `Screen`,
//! `Terminal`, or `Selection` are not ported.

use super::compress::lz4;
use super::highlight;
use super::hyperlink;
use super::mem as terminal_mem;
use super::page::{self, Capacity, Cell as PageCell, PAGE_SIZE_MIN, Page, Row};
use super::page_alloc::PageAlloc;
use super::point::{self, Coordinate, Point, Tag};
use super::size::{self, CellCountInt};
use super::style;

/// The maximum number of idle standard-size pages retained for reuse.
pub const PAGE_PREHEAT: usize = 4;

/// The number of nodes we preheat the node pool with.
pub const NODE_PREHEAT: usize = 1;

/// The number of pins we preheat the pin pool with.
pub const PIN_PREHEAT: usize = 2;

/// The standard page capacity used as a starting point for all pages.
pub const STD_CAPACITY: Capacity = page::STD_CAPACITY;

/// The byte size required for a standard page.
pub fn std_size() -> usize {
    Page::layout(STD_CAPACITY).total_size
}

/// Free a page's backing allocation according to its ownership kind.
///
/// A pooled page always owns a full standard-size allocation even when it was
/// re-laid out at a smaller capacity, so it cannot use [`Page::deinit`] (which
/// derives the size from the current capacity).
fn free_page_alloc(page: &mut Page, owned: Owned) {
    match owned {
        Owned::Pool => {
            let Some(ptr) = std::ptr::NonNull::new(page.memory) else {
                return;
            };
            // SAFETY: a pooled page was allocated with the standard layout
            // and is freed exactly once.
            unsafe { PageAlloc::free(ptr, std_size(), PAGE_SIZE_MIN) };
            page.memory = std::ptr::null_mut();
        }
        Owned::Heap => page.deinit(),
    }
}

/// Ghostty's `kitty.graphics.unicode.placeholder`.
// TODO: switch to the kitty module once `kitty.graphics.unicode` is ported.
pub const PLACEHOLDER: u32 = 0x10EEEE;

/// A stable identifier for a node slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub usize);

/// A stable identifier for a pin slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PinId(pub usize);

/// How a node's page backing memory was allocated.
///
/// Pool-owned memory is always a full standard-size item from the memory
/// pool, regardless of the page layout size. Heap-owned memory is allocated
/// directly with the page allocator and is exactly its layout size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owned {
    /// Backed by a standard-size memory pool item.
    Pool,
    /// Backed by an exact-size heap allocation.
    Heap,
}

/// The physical representation currently stored by a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Page contents are resident and directly accessible.
    Resident,
    /// Page contents are encoded and the physical mapping is discarded.
    Compressed,
}

/// A compressed page retaining its original virtual mapping.
///
/// The [`Page`] value is moved here unchanged, so its metadata and backing
/// pointer remain valid. Only the encoded block is additional storage.
pub struct CompressedPage {
    /// The page value whose resident mapping is retained.
    pub page: Page,
    /// Exact encoded representation of the page memory.
    pub encoded: Box<[u8]>,
    /// Row flags live in discarded backing; apply their reset on decode.
    clear_dirty_on_decode: bool,
}

/// The physical representation of the page contents.
pub enum Data {
    /// A resident page.
    Resident(Page),
    /// A compressed page with a retained (but discarded) mapping.
    Compressed(CompressedPage),
}

/// A single node within the page list.
pub struct Node {
    prev: Option<NodeId>,
    next: Option<NodeId>,
    data: Option<Data>,
    /// Globally unique reference generation for this page.
    pub serial: u64,
    /// How the page backing memory was allocated.
    pub owned: Owned,
}

impl Node {
    const fn new(data: Data, serial: u64, owned: Owned) -> Self {
        Self {
            prev: None,
            next: None,
            data: Some(data),
            serial,
            owned,
        }
    }

    /// The previous node in the list, if any.
    pub const fn prev(&self) -> Option<NodeId> {
        self.prev
    }

    /// The next node in the list, if any.
    pub const fn next(&self) -> Option<NodeId> {
        self.next
    }

    /// The current storage representation.
    pub const fn storage(&self) -> Storage {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(_) => Storage::Resident,
            Data::Compressed(_) => Storage::Compressed,
        }
    }

    /// True if this node's page is compressed.
    pub fn is_compressed(&self) -> bool {
        self.storage() == Storage::Compressed
    }

    /// The number of rows in this node's page, without restoring it.
    pub fn rows(&self) -> usize {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(page) => usize::from(page.size.rows),
            Data::Compressed(compressed) => usize::from(compressed.page.size.rows),
        }
    }

    /// The number of columns in this node's page, without restoring it.
    pub fn cols(&self) -> usize {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(page) => usize::from(page.size.cols),
            Data::Compressed(compressed) => usize::from(compressed.page.size.cols),
        }
    }

    /// The capacity of this node's page, without restoring it.
    pub const fn capacity(&self) -> Capacity {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(page) => page.capacity,
            Data::Compressed(compressed) => compressed.page.capacity,
        }
    }

    /// The raw backing mapping length, without restoring the page.
    pub fn raw_len(&self) -> usize {
        Page::layout(self.capacity()).total_size
    }

    /// Return the resident page, restoring it if necessary.
    ///
    /// WARNING: this decompresses compressed pages.
    pub fn page(&mut self) -> &mut Page {
        let needs_restore = matches!(
            self.data.as_ref().expect("node has no data"),
            Data::Compressed(_)
        );
        if needs_restore {
            if !self.prepare_backing_for_reuse() {
                let layout = std::alloc::Layout::from_size_align(self.raw_len(), PAGE_SIZE_MIN)
                    .expect("invalid page layout");
                std::alloc::handle_alloc_error(layout);
            }
            let Some(Data::Compressed(mut compressed)) = self.data.take() else {
                unreachable!();
            };
            // SAFETY: the retained mapping belongs to this page and is
            // still allocated. `len` comes from the same layout used to
            // allocate it.
            let len = Page::layout(compressed.page.capacity).total_size;
            let bytes = unsafe { std::slice::from_raw_parts_mut(compressed.page.memory, len) };
            lz4::decompress(&compressed.encoded, bytes)
                .expect("failed to restore compressed terminal page");
            if compressed.clear_dirty_on_decode {
                clear_page_dirty(&mut compressed.page);
            }
            self.data = Some(Data::Resident(compressed.page));
        }

        match self.data.as_mut().expect("node has no data") {
            Data::Resident(page) => page,
            Data::Compressed(_) => unreachable!(),
        }
    }

    /// Return the terminal page only when its raw memory is resident.
    pub const fn page_if_resident(&mut self) -> Option<&mut Page> {
        match self.data.as_mut().expect("node has no data") {
            Data::Resident(page) => Some(page),
            Data::Compressed(_) => None,
        }
    }

    /// Return page metadata without restoring a compressed page.
    pub const fn metadata(&self) -> Metadata<'_> {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(page) => Metadata { page },
            Data::Compressed(compressed) => Metadata {
                page: &compressed.page,
            },
        }
    }

    /// Recommit the retained mapping before writing or recycling it.
    fn prepare_backing_for_reuse(&mut self) -> bool {
        let Some((page, _)) = self.compressed_parts() else {
            return true;
        };
        let ptr = std::ptr::NonNull::new(page.memory).expect("missing page backing");
        // SAFETY: the compressed node retains this discarded allocation.
        unsafe { PageAlloc::restore(ptr, self.raw_len()) }
    }

    /// Move the page out of this node without decoding it.
    ///
    /// Any encoded storage is dropped. The retained mapping is returned so
    /// the caller can free it through the same ownership path used for live
    /// pages.
    fn take_page(&mut self) -> Page {
        match self.data.take().expect("node has no data") {
            Data::Resident(page) => page,
            Data::Compressed(compressed) => compressed.page,
        }
    }

    /// Replace this node's data. Used by compression.
    fn replace_data(&mut self, data: Data) {
        self.data = Some(data);
    }

    /// Return the compressed page and its encoded block, if compressed.
    fn compressed_parts(&self) -> Option<(&Page, &[u8])> {
        match self.data.as_ref().expect("node has no data") {
            Data::Resident(_) => None,
            Data::Compressed(compressed) => Some((&compressed.page, &compressed.encoded)),
        }
    }
}

/// Read a sequence of cold pages without committing their discarded mappings.
/// Equal layouts can reuse one page-aligned allocation across the whole walk.
#[derive(Default)]
pub(super) struct PageScratch(Option<Page>);

impl PageScratch {
    pub(super) fn read<'a>(&'a mut self, node: &'a Node) -> Result<&'a Page, PageError> {
        let compressed = match node.data.as_ref().expect("node has no data") {
            Data::Resident(page) => return Ok(page),
            Data::Compressed(compressed) => compressed,
        };
        let original = &compressed.page;
        if self
            .0
            .as_ref()
            .is_none_or(|page| page.capacity != original.capacity)
        {
            self.0 = Some(Page::init(original.capacity)?);
        }
        let page = self.0.as_mut().unwrap();
        // SAFETY: this privately owned Page has the exact source layout.
        // The decoder overwrites the entire allocation on success; on failure
        // no reference to the partially overwritten backing escapes.
        let output = unsafe { std::slice::from_raw_parts_mut(page.memory, node.raw_len()) };
        lz4::decompress(&compressed.encoded, output).map_err(|_| PageError::OutOfSpace)?;
        page.size = original.size;
        page.dirty = original.dirty;
        if compressed.clear_dirty_on_decode {
            clear_page_dirty(page);
        }
        Ok(page)
    }
}

/// A page whose contents are available without changing a compressed node's
/// storage state.
///
/// A resident page is borrowed directly. A compressed page is decoded into an
/// independently owned, page-aligned allocation.
pub enum PreservedPage {
    /// The node's resident page can be borrowed directly.
    Borrowed(NodeId),
    /// An independently owned decoded page.
    Owned(Box<Page>),
}

impl PreservedPage {
    /// Return the read-only page represented by this value.
    pub fn page<'a>(&'a self, list: &'a mut PageList) -> &'a Page {
        match self {
            Self::Borrowed(node) => list.page(*node),
            Self::Owned(page) => page,
        }
    }

    /// The borrowed node id, if this page is borrowed.
    pub const fn node_id(&self) -> Option<NodeId> {
        match self {
            Self::Borrowed(node) => Some(*node),
            Self::Owned(_) => None,
        }
    }

    /// True if this preserved page owns decoded storage.
    pub const fn is_owned(&self) -> bool {
        matches!(self, Self::Owned(_))
    }

    /// Release storage owned by this preserved page.
    ///
    /// Storage is also released by [`Drop`]; this method exists to make the
    /// release explicit at call sites.
    pub fn deinit(self) {}
}

impl Drop for PreservedPage {
    fn drop(&mut self) {
        if let Self::Owned(page) = self {
            page.deinit();
        }
    }
}

/// Borrowed page metadata that never restores compressed contents.
#[derive(Clone, Copy)]
pub struct Metadata<'a> {
    page: &'a Page,
}

impl Metadata<'_> {
    /// The number of rows in the page.
    pub fn rows(&self) -> usize {
        usize::from(self.page.size.rows)
    }

    /// The number of columns in the page.
    pub fn cols(&self) -> usize {
        usize::from(self.page.size.cols)
    }

    /// The page capacity.
    pub const fn capacity(&self) -> Capacity {
        self.page.capacity
    }
}

/// A fixed x/y coordinate within a page list.
///
/// A pin is only valid until the page list is modified in a way that may
/// invalidate page identity or shuffle rows. Tracked pins (see
/// [`PageList::track_pin`]) are updated automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pin {
    /// The node containing this pin.
    pub node: NodeId,
    /// The row within the node's page.
    pub y: CellCountInt,
    /// The column within the row.
    pub x: CellCountInt,
    /// True when this pin tracked content that was pruned and could not be
    /// moved to a meaningful location.
    pub garbage: bool,
}

impl Pin {
    /// Create a pin at a node's top-left.
    pub const fn new(node: NodeId) -> Self {
        Self {
            node,
            y: 0,
            x: 0,
            garbage: false,
        }
    }

    /// Create a pin at an explicit coordinate.
    pub const fn at(node: NodeId, x: CellCountInt, y: CellCountInt) -> Self {
        Self {
            node,
            y,
            x,
            garbage: false,
        }
    }

    /// True if the pins have the same node, row, and column.
    pub fn eql(self, other: Self) -> bool {
        self.node == other.node && self.y == other.y && self.x == other.x
    }

    /// Move left `n` columns. `n` must fit within the row.
    pub fn left(self, n: usize) -> Self {
        assert!(n <= usize::from(self.x));
        let mut result = self;
        result.x -= n as CellCountInt;
        result
    }

    /// Move right `n` columns. `n` must fit within the row.
    pub const fn right(self, n: usize) -> Self {
        let mut result = self;
        result.x = result.x.saturating_add(n as CellCountInt);
        result
    }

    /// Move left `n` columns, clamping at the start of the row.
    pub const fn left_clamp(self, n: CellCountInt) -> Self {
        let mut result = self;
        result.x = result.x.saturating_sub(n);
        result
    }

    /// Move right `n` columns, saturating at the integer limit.
    ///
    /// A bare pin has no page width, so use [`PageList::pin_right_clamp`] when
    /// clamping at the row's final cell is required.
    pub const fn right_clamp(self, n: CellCountInt) -> Self {
        let mut result = self;
        result.x = result.x.saturating_add(n);
        result
    }
}

/// Resolved geometry for one cell of an OSC 66 text block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextBlockCellInfo {
    /// The cell that stores the text for this character. For a part cell this
    /// is the cell itself, since parts are self-contained.
    pub anchor: Pin,
    /// The raw cell at `anchor`.
    pub anchor_cell: PageCell,
    /// Layout of the complete block.
    pub layout: crate::terminal::text_sizing::TextBlock,
    /// This cell's column and row in the complete block.
    pub x: u16,
    pub y: u16,
    /// The part this cell belongs to, if it was drawn with `x`/`y`/`c`/`r`.
    pub part: Option<crate::terminal::text_sizing::BlockPart>,
    /// True when the cell carries its own metadata and text.
    pub self_contained: bool,
}

/// A contiguous run of visible cells belonging to one text block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBlockSpan {
    /// Screen columns in the row that show part of the block.
    pub columns: std::ops::Range<CellCountInt>,
    /// Position of the first cell in `columns` within the complete block.
    pub offset: (u16, u16),
    /// Layout of the complete block.
    pub layout: crate::terminal::text_sizing::TextBlock,
    /// The cell that stores the raw text for the character.
    pub anchor: Pin,
    /// Raw cell at `anchor`, for style and managed-memory lookups.
    pub raw_anchor: PageCell,
    /// The user grapheme tail stored at `anchor` (metadata stripped).
    pub grapheme: Vec<u32>,
}

/// Which subset of a row's cells a pin query returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellSubset {
    /// All cells in the row.
    All,
    /// Cells up to and including the pin's column.
    Left,
    /// Cells from the pin's column to the end.
    Right,
}

/// Number of node slots in one stable arena chunk.
///
/// Chunking keeps node addresses stable without one heap allocation per node,
/// which matters for scrollback with many pages.
const NODES_PER_CHUNK: usize = 8;

/// A standard allocation, zeroed except for a possibly discarded prefix.
/// A smaller layout never writes beyond its prefix, so the next layout can
/// safely grow without clearing the untouched tail.
struct IdlePage {
    memory: std::ptr::NonNull<u8>,
    discarded: usize,
}

impl IdlePage {
    fn free(self) {
        // SAFETY: idle entries exclusively own a standard allocation.
        unsafe { PageAlloc::free(self.memory, std_size(), PAGE_SIZE_MIN) };
    }

    fn into_zeroed(self) -> Option<std::ptr::NonNull<u8>> {
        if self.discarded != 0 {
            // SAFETY: this is the exact prefix discarded before pooling.
            if !unsafe { PageAlloc::restore(self.memory, self.discarded) } {
                self.free();
                return None;
            }
            if !PageAlloc::RESTORES_ZEROED {
                // SAFETY: the restored prefix is writable again.
                unsafe { self.memory.as_ptr().write_bytes(0, self.discarded) };
            }
        }
        Some(self.memory)
    }
}

/// An owned memory pool shared by pages, nodes, and pins.
pub struct MemoryPool {
    /// Stable chunked slot arena for nodes.
    ///
    /// A node never moves once allocated, so raw page pointers held across page
    /// allocation remain valid, just as they do with Ghostty's heap-allocated
    /// intrusive nodes.
    #[allow(clippy::vec_box, reason = "node addresses must survive vector growth")]
    nodes: Vec<Box<[Option<Node>; NODES_PER_CHUNK]>>,
    /// The number of node slots ever allocated.
    next_node: usize,
    /// Free node slots.
    free_nodes: Vec<NodeId>,
    /// Idle standard-size page items.
    pages: Vec<IdlePage>,
    /// Slot arena for tracked pins.
    pins: Vec<Option<Pin>>,
    /// Free pin slots.
    free_pins: Vec<PinId>,
}

impl MemoryPool {
    /// Create a pool with `preheat` idle standard-size page items.
    pub fn init(preheat: usize) -> Result<Self, PageError> {
        let mut pool = Self {
            nodes: Vec::with_capacity(NODE_PREHEAT.min(NODES_PER_CHUNK)),
            next_node: 0,
            free_nodes: Vec::new(),
            pages: Vec::with_capacity(preheat),
            pins: Vec::with_capacity(PIN_PREHEAT),
            free_pins: Vec::new(),
        };
        for _ in 0..preheat {
            let memory =
                PageAlloc::alloc(std_size(), PAGE_SIZE_MIN).ok_or(PageError::OutOfMemory)?;
            pool.pages.push(IdlePage {
                memory,
                discarded: 0,
            });
        }
        Ok(pool)
    }

    /// Create an empty pool without preheated pages.
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            next_node: 0,
            free_nodes: Vec::new(),
            pages: Vec::new(),
            pins: Vec::new(),
            free_pins: Vec::new(),
        }
    }

    /// Release all page memory.
    pub fn deinit(&mut self) {
        for chunk in self.nodes.drain(..) {
            for node in chunk.into_iter().flatten() {
                let mut node = node;
                let owned = node.owned;
                let mut page = node.take_page();
                free_page_alloc(&mut page, owned);
            }
        }
        self.next_node = 0;
        self.free_nodes.clear();
        for page in self.pages.drain(..) {
            page.free();
        }
        self.pins.clear();
        self.free_pins.clear();
    }

    /// Reset the pool, optionally retaining capacity.
    pub fn reset(&mut self, mode: ResetMode) -> bool {
        let mut reclaimed = false;
        let retain = match mode {
            ResetMode::RetainCapacity => self.pages.len(),
            ResetMode::RetainWithLimit(limit) => limit / std_size(),
            ResetMode::FreeAll => 0,
        };

        while self.pages.len() > retain {
            self.pages.pop().expect("page pool non-empty").free();
            reclaimed = true;
        }

        // Free slots are still live slab entries; retain them so reset does
        // not leak reusable node/pin identity.
        reclaimed
    }

    /// The number of idle standard page items.
    pub const fn free_page_count(&self) -> usize {
        self.pages.len()
    }

    fn alloc_node(&mut self, data: Data, serial: u64, owned: Owned) -> NodeId {
        let node = Node::new(data, serial, owned);
        if let Some(id) = self.free_nodes.pop() {
            debug_assert!(self.nodes[id.0 / NODES_PER_CHUNK][id.0 % NODES_PER_CHUNK].is_none());
            self.put_node(id, node);
            id
        } else {
            let id = NodeId(self.next_node);
            if id.0.is_multiple_of(NODES_PER_CHUNK) {
                self.nodes.push(Box::new(std::array::from_fn(|_| None)));
            }
            self.put_node(id, node);
            self.next_node += 1;
            id
        }
    }

    fn free_node(&mut self, id: NodeId) {
        self.take_node(id);
        self.free_nodes.push(id);
    }

    /// Borrow a node slot.
    fn node(&self, id: NodeId) -> &Node {
        self.nodes[id.0 / NODES_PER_CHUNK][id.0 % NODES_PER_CHUNK]
            .as_ref()
            .expect("invalid node id")
    }

    /// Mutably borrow a node slot.
    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.nodes[id.0 / NODES_PER_CHUNK][id.0 % NODES_PER_CHUNK]
            .as_mut()
            .expect("invalid node id")
    }

    /// Remove a node from its slot.
    fn take_node(&mut self, id: NodeId) -> Option<Node> {
        self.nodes[id.0 / NODES_PER_CHUNK][id.0 % NODES_PER_CHUNK].take()
    }

    /// Store a node in its slot.
    fn put_node(&mut self, id: NodeId, node: Node) {
        self.nodes[id.0 / NODES_PER_CHUNK][id.0 % NODES_PER_CHUNK] = Some(node);
    }

    fn alloc_pin(&mut self, pin: Pin) -> PinId {
        if let Some(id) = self.free_pins.pop() {
            debug_assert!(self.pins[id.0].is_none());
            self.pins[id.0] = Some(pin);
            id
        } else {
            let id = PinId(self.pins.len());
            self.pins.push(Some(pin));
            id
        }
    }

    fn free_pin(&mut self, id: PinId) {
        debug_assert!(self.pins[id.0].is_some());
        self.pins[id.0] = None;
        self.free_pins.push(id);
    }
}

impl Default for MemoryPool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MemoryPool {
    fn drop(&mut self) {
        self.deinit();
    }
}

/// How [`MemoryPool::reset`] treats retained page items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    /// Retain all currently idle page items.
    RetainCapacity,
    /// Retain at most the given number of bytes worth of page items.
    RetainWithLimit(usize),
    /// Release every idle page item.
    FreeAll,
}

/// Page list initialization options.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The initial active-area column count.
    pub cols: CellCountInt,
    /// The initial active-area row count.
    pub rows: CellCountInt,
    /// The maximum bytes allocated for pages. `None` is unlimited.
    pub max_size: Option<usize>,
    /// The maximum scrollback rows, excluding the active area.
    pub max_lines: Option<usize>,
}

impl Options {
    /// Options with the given dimensions and no explicit limits.
    pub const fn new(cols: CellCountInt, rows: CellCountInt) -> Self {
        Self {
            cols,
            rows,
            max_size: None,
            max_lines: None,
        }
    }
}

/// A page-list error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageError {
    /// The allocator could not satisfy an allocation.
    OutOfMemory,
    /// A requested page layout is too large.
    OutOfSize,
    /// Page capacity arithmetic overflowed.
    OutOfSpace,
}

impl From<page::PageError> for PageError {
    fn from(value: page::PageError) -> Self {
        match value {
            page::PageError::OutOfMemory => Self::OutOfMemory,
        }
    }
}

impl From<page::CapacityError> for PageError {
    fn from(value: page::CapacityError) -> Self {
        match value {
            page::CapacityError::OutOfMemory => Self::OutOfMemory,
        }
    }
}

impl From<IncreaseCapacityError> for PageError {
    fn from(value: IncreaseCapacityError) -> Self {
        match value {
            IncreaseCapacityError::OutOfMemory => Self::OutOfMemory,
            IncreaseCapacityError::OutOfSpace => Self::OutOfSpace,
        }
    }
}

/// The viewport location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewport {
    /// Pinned to the active area.
    Active,
    /// Pinned to the top of the screen.
    Top,
    /// Pinned to the internal viewport pin.
    Pin,
}

/// A fast double-ended iterator over rows of a page list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Toward the start of the list.
    LeftUp,
    /// Toward the end of the list.
    RightDown,
}

/// The list of pages in the screen.
pub struct PageList {
    /// The memory pool this list draws from.
    pool: MemoryPool,
    /// First (oldest) node.
    first: Option<NodeId>,
    /// Last (newest) node.
    last: Option<NodeId>,
    /// Next globally unique page generation.
    page_serial: u64,
    /// First serial in the current whole-list validity epoch.
    page_serial_epoch: u64,
    /// Logical bytes of raw backing mappings owned by active nodes.
    page_size: usize,
    /// Incremental compression continuation state.
    page_compression: IncrementalCompressionState,
    /// Extra rows captured above and below the viewport by the renderer.
    compression_overscan: (CellCountInt, CellCountInt),
    /// A node available for immediate reuse during reflow.
    #[allow(dead_code)]
    recycle_node: Option<NodeId>,
    /// Recent grow capacity hints.
    grow_hints: [Option<GrowHint>; GROW_HINT_PAGES],
    /// Next grow hint ring slot.
    grow_hint_next: usize,
    /// Scrollback limits.
    limits: Limits,
    /// Cached total number of rows.
    pub total_rows: usize,
    /// Tracked pin ids in insertion order.
    tracked_pins: Vec<PinId>,
    /// Viewport location.
    viewport: Viewport,
    /// Internal viewport pin, always tracked.
    viewport_pin: PinId,
    /// Cached viewport pin row offset.
    viewport_pin_row_offset: Option<usize>,
    /// Desired screen columns.
    pub cols: CellCountInt,
    /// Desired screen rows.
    pub rows: CellCountInt,
    /// Nesting count for paused integrity checks.
    pause_integrity_checks: usize,
    /// True once `deinit` has run.
    deinited: bool,
}

impl PageList {
    /// Initialize a page list containing a single active area.
    pub fn init(opts: Options) -> Result<Self, PageError> {
        let cols = opts.cols;
        let rows = opts.rows;

        let mut pool = MemoryPool::new();
        let mut page_serial = 0u64;
        let mut page_size = 0usize;
        let (first, last) =
            Self::init_pages(&mut pool, &mut page_serial, &mut page_size, cols, rows)?;

        let mut limits = Limits::init(cols, rows);
        limits.set(LimitKey::Bytes, opts.max_size);
        limits.set(LimitKey::Lines, opts.max_lines);

        let viewport_pin = pool.alloc_pin(Pin::new(first));
        let mut tracked_pins = Vec::with_capacity(PIN_PREHEAT);
        tracked_pins.push(viewport_pin);

        let result = Self {
            pool,
            first: Some(first),
            last: Some(last),
            page_serial,
            page_serial_epoch: 0,
            page_size,
            page_compression: IncrementalCompressionState::default(),
            compression_overscan: (0, 0),
            recycle_node: None,
            grow_hints: [None; GROW_HINT_PAGES],
            grow_hint_next: 0,
            limits,
            total_rows: usize::from(rows),
            tracked_pins,
            viewport: Viewport::Active,
            viewport_pin,
            viewport_pin_row_offset: None,
            cols,
            rows,
            pause_integrity_checks: 0,
            deinited: false,
        };
        result.assert_integrity();
        Ok(result)
    }

    /// Release all page memory.
    pub fn deinit(&mut self) {
        if self.deinited {
            return;
        }
        self.deinited = true;
        self.assert_integrity();
        self.first = None;
        self.last = None;
        self.tracked_pins.clear();
        self.pool.deinit();
    }

    /// Reset the page list to an empty active area.
    ///
    /// This preserves tracked-pin identity: every tracked pin is moved to the
    /// new first page's top-left and marked garbage, except the viewport pin.
    pub fn reset(&mut self) {
        self.page_compression.reset();
        self.page_serial_epoch = self.page_serial;

        let cap = initial_capacity(self.cols);
        assert!(cap.rows > 0);
        let page_count = usize::from(self.rows).div_ceil(usize::from(cap.rows));

        self.release_pages();
        let _ = self
            .pool
            .reset(ResetMode::RetainWithLimit(page_count * std_size()));

        let mut page_serial = self.page_serial;
        let mut page_size = 0usize;
        let (first, last) = Self::init_pages(
            &mut self.pool,
            &mut page_serial,
            &mut page_size,
            self.cols,
            self.rows,
        )
        .expect("initPages failed during reset");
        self.first = Some(first);
        self.last = Some(last);
        self.page_serial = page_serial;
        self.page_size = page_size;
        self.total_rows = usize::from(self.rows);

        self.grow_hints = [None; GROW_HINT_PAGES];
        self.grow_hint_next = 0;

        for id in self.tracked_pins.clone() {
            let pin = self.pin_mut(id);
            pin.node = first;
            pin.x = 0;
            pin.y = 0;
            pin.garbage = true;
        }
        self.pin_mut(self.viewport_pin).garbage = false;
        self.viewport = Viewport::Active;
        self.assert_integrity();
    }

    /// The first node in the list.
    pub const fn first(&self) -> Option<NodeId> {
        self.first
    }

    /// The last node in the list.
    pub const fn last(&self) -> Option<NodeId> {
        self.last
    }

    /// Borrow a node.
    pub fn node(&self, id: NodeId) -> &Node {
        self.pool.node(id)
    }

    /// Mutably borrow a node.
    pub fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.pool.node_mut(id)
    }

    /// The node following `id`, if any.
    pub fn next_node(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).next
    }

    /// The node preceding `id`, if any.
    pub fn prev_node(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).prev
    }

    /// The number of rows in a node's page, without restoring it.
    pub fn node_rows(&self, id: NodeId) -> usize {
        self.node(id).rows()
    }

    /// The number of columns in a node's page, without restoring it.
    pub fn node_cols(&self, id: NodeId) -> usize {
        self.node(id).cols()
    }

    /// The capacity of a node's page, without restoring it.
    pub fn node_capacity(&self, id: NodeId) -> Capacity {
        self.node(id).capacity()
    }

    /// Borrow a page, restoring it if compressed.
    pub fn page(&mut self, id: NodeId) -> &mut Page {
        self.node_mut(id).page()
    }

    /// Borrow two distinct pages at once.
    ///
    /// This keeps the two borrows disjoint at the pool level instead of
    /// deriving a pointer from one page and then reborrowing the whole node
    /// arena for the other.
    pub fn pages_mut(&mut self, a: NodeId, b: NodeId) -> (&mut Page, &mut Page) {
        assert_ne!(a, b, "pages_mut requires two distinct nodes");
        let (chunk_a, slot_a) = (a.0 / NODES_PER_CHUNK, a.0 % NODES_PER_CHUNK);
        let (chunk_b, slot_b) = (b.0 / NODES_PER_CHUNK, b.0 % NODES_PER_CHUNK);
        assert!(chunk_a < self.pool.nodes.len() && chunk_b < self.pool.nodes.len());
        if chunk_a == chunk_b {
            let [a, b] = self.pool.nodes[chunk_a]
                .get_disjoint_mut([slot_a, slot_b])
                .expect("invalid node id");
            (
                a.as_mut().expect("invalid node id").page(),
                b.as_mut().expect("invalid node id").page(),
            )
        } else {
            let [chunk_a, chunk_b] = self
                .pool
                .nodes
                .get_disjoint_mut([chunk_a, chunk_b])
                .expect("invalid node id");
            let a = chunk_a[slot_a].as_mut().expect("invalid node id");
            let b = chunk_b[slot_b].as_mut().expect("invalid node id");
            (a.page(), b.page())
        }
    }

    /// Borrow a resident page without restoring.
    pub fn page_if_resident(&mut self, id: NodeId) -> Option<&mut Page> {
        self.node_mut(id).page_if_resident()
    }

    /// The current viewport location.
    pub const fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// Logical bytes of raw backing mappings owned by active nodes.
    pub const fn page_size(&self) -> usize {
        self.page_size
    }

    /// The next page generation that will be assigned.
    pub const fn page_serial(&self) -> u64 {
        self.page_serial
    }

    /// The first serial in the current whole-list validity epoch.
    pub const fn page_serial_epoch(&self) -> u64 {
        self.page_serial_epoch
    }

    /// The number of idle standard-size pages retained by the pool.
    pub const fn free_pool_pages(&self) -> usize {
        self.pool.free_page_count()
    }

    fn init_pages(
        pool: &mut MemoryPool,
        serial: &mut u64,
        page_size: &mut usize,
        cols: CellCountInt,
        rows: CellCountInt,
    ) -> Result<(NodeId, NodeId), PageError> {
        let cap = initial_capacity(cols);
        let layout = Page::layout(cap);
        assert!(layout.total_size <= size::MAX_PAGE_SIZE as usize);

        let mut first: Option<NodeId> = None;
        let mut last: Option<NodeId> = None;
        let mut rem = usize::from(rows);

        while rem > 0 {
            let (id, item_size) = create_page_ext(pool, cap, false, serial)?;
            let count = {
                let page = pool.node_mut(id).page();
                page.size.rows = rem.min(usize::from(cap.rows)) as CellCountInt;
                usize::from(page.size.rows)
            };

            link_append(pool, &mut first, &mut last, id);
            *page_size += item_size;
            rem -= count;
        }

        Ok((
            first.expect("page list is empty"),
            last.expect("page list is empty"),
        ))
    }

    fn release_pages(&mut self) {
        let mut current = self.first.take();
        self.last = None;
        while let Some(id) = current {
            let next = self.node(id).next;
            self.destroy_node_ext(id, DestroyMode::Reclaim, false);
            current = next;
        }
    }

    /// Assert that the list is in a valid state (debug builds only).
    pub fn assert_integrity(&self) {
        if cfg!(debug_assertions)
            && let Err(err) = self.verify_integrity()
        {
            panic!("PageList integrity check failed: {err:?}");
        }
    }

    /// Pause or resume integrity checks.
    pub const fn pause_integrity_checks(&mut self, pause: bool) {
        if pause {
            self.pause_integrity_checks += 1;
        } else {
            self.pause_integrity_checks = self.pause_integrity_checks.saturating_sub(1);
        }
    }

    /// Verify the integrity of the list.
    pub fn verify_integrity(&self) -> Result<(), IntegrityError> {
        if self.pause_integrity_checks > 0 {
            return Ok(());
        }

        let viewport_pin = self.pin_get(self.viewport_pin);
        if viewport_pin.garbage {
            return Err(IntegrityError::ViewportPinGarbage);
        }

        let mut actual_total = 0usize;
        let mut current = self.first;
        while let Some(id) = current {
            let node = self.node(id);
            actual_total += node.rows();
            if node.serial < self.page_serial_epoch {
                return Err(IntegrityError::PageSerialInvalid);
            }
            current = node.next;
        }

        if actual_total != self.total_rows {
            return Err(IntegrityError::TotalRowsMismatch);
        }

        if self.total_rows > usize::from(self.rows) {
            let history_rows = self.total_rows - usize::from(self.rows);
            if history_rows > self.limits.max(LimitKey::Lines)
                && self.first != Some(self.get_top_left(Tag::Active).node)
            {
                return Err(IntegrityError::MaxLinesExceeded);
            }
        }

        for &id in &self.tracked_pins {
            if !self.pin_is_valid(self.pin_get(id)) {
                return Err(IntegrityError::TrackedPinInvalid);
            }
        }

        if self.viewport == Viewport::Pin {
            let pin = self.pin_get(self.viewport_pin);
            let actual_offset = self
                .compute_pin_row_offset(pin)
                .ok_or(IntegrityError::ViewportPinOffsetMismatch)?;
            if let Some(cached) = self.viewport_pin_row_offset
                && cached != actual_offset
            {
                return Err(IntegrityError::ViewportPinOffsetMismatch);
            }
            let rows = self.total_rows - actual_offset;
            if rows < usize::from(self.rows) {
                return Err(IntegrityError::ViewportPinInsufficientRows);
            }
        }

        Ok(())
    }

    fn compute_pin_row_offset(&self, pin: Pin) -> Option<usize> {
        let mut offset = 0usize;
        let mut current = self.last;
        while let Some(id) = current {
            offset += self.node_rows(id);
            if id == pin.node {
                offset -= usize::from(pin.y);
                return Some(self.total_rows - offset);
            }
            current = self.node(id).prev;
        }
        None
    }
}

impl Drop for PageList {
    fn drop(&mut self) {
        self.deinit();
    }
}

impl std::fmt::Debug for PageList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageList")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("total_rows", &self.total_rows)
            .field("total_pages", &self.total_pages())
            .field("page_size", &self.page_size)
            .field("viewport", &self.viewport)
            .finish_non_exhaustive()
    }
}

/// Integrity check failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityError {
    /// The viewport pin became garbage.
    ViewportPinGarbage,
    /// A live page serial predates the current epoch.
    PageSerialInvalid,
    /// The cached total row count does not match the list.
    TotalRowsMismatch,
    /// The line limit is exceeded by a prunable page.
    MaxLinesExceeded,
    /// A tracked pin does not point at a live coordinate.
    TrackedPinInvalid,
    /// The cached viewport pin offset is stale.
    ViewportPinOffsetMismatch,
    /// The viewport pin does not have enough rows below it.
    ViewportPinInsufficientRows,
}

/// Calculate the initial capacity for a new page for a given column count.
///
/// This attempts to fit within a standard page but returns a larger capacity
/// when the column count cannot fit.
pub fn initial_capacity(cols: CellCountInt) -> Capacity {
    if let Ok(cap) = STD_CAPACITY.adjust(page::Adjustment { cols: Some(cols) }) {
        return cap;
    }

    let mut cap = STD_CAPACITY;
    cap.cols = cols;
    cap
}

fn link_append(
    pool: &mut MemoryPool,
    first: &mut Option<NodeId>,
    last: &mut Option<NodeId>,
    id: NodeId,
) {
    {
        let node = pool.node_mut(id);
        node.prev = *last;
        node.next = None;
    }
    if let Some(prev) = *last {
        pool.node_mut(prev).next = Some(id);
    } else {
        *first = Some(id);
    }
    *last = Some(id);
}

impl PageList {
    fn link_append(&mut self, id: NodeId) {
        let last = self.last;
        {
            let node = self.node_mut(id);
            node.prev = last;
            node.next = None;
        }
        if let Some(prev) = last {
            self.node_mut(prev).next = Some(id);
        } else {
            self.first = Some(id);
        }
        self.last = Some(id);
    }

    fn link_prepend(&mut self, id: NodeId) {
        let first = self.first;
        {
            let node = self.node_mut(id);
            node.next = first;
            node.prev = None;
        }
        if let Some(next) = first {
            self.node_mut(next).prev = Some(id);
        } else {
            self.last = Some(id);
        }
        self.first = Some(id);
    }

    fn link_insert_after(&mut self, anchor: NodeId, id: NodeId) {
        let next = self.node(anchor).next;
        {
            let node = self.node_mut(id);
            node.prev = Some(anchor);
            node.next = next;
        }
        self.node_mut(anchor).next = Some(id);
        if let Some(next) = next {
            self.node_mut(next).prev = Some(id);
        } else {
            self.last = Some(id);
        }
    }

    fn link_insert_before(&mut self, anchor: NodeId, id: NodeId) {
        let prev = self.node(anchor).prev;
        {
            let node = self.node_mut(id);
            node.next = Some(anchor);
            node.prev = prev;
        }
        self.node_mut(anchor).prev = Some(id);
        if let Some(prev) = prev {
            self.node_mut(prev).next = Some(id);
        } else {
            self.first = Some(id);
        }
    }

    fn unlink(&mut self, id: NodeId) {
        // Removal alone doesn't advance page_serial. Don't resume through
        // a detached slot, even if the active and visible pages didn't move.
        self.page_compression.resume = None;
        let prev = self.node(id).prev;
        let next = self.node(id).next;
        if let Some(prev) = prev {
            self.node_mut(prev).next = next;
        } else {
            self.first = next;
        }
        if let Some(next) = next {
            self.node_mut(next).prev = prev;
        } else {
            self.last = prev;
        }
        {
            let node = self.node_mut(id);
            node.prev = None;
            node.next = None;
        }
    }

    /// Erase a single page from the front or back of the list.
    ///
    /// This updates tracked pin targets and byte accounting but not the total
    /// row count; callers own row accounting.
    fn erase_page(&mut self, id: NodeId, mode: DestroyMode) {
        debug_assert!(self.node(id).prev.is_some() || self.node(id).next.is_some());
        debug_assert!(self.node(id).prev.is_none() || self.node(id).next.is_none());

        let replacement = self.node(id).prev.or_else(|| self.node(id).next);
        for pin_id in self.tracked_pins.clone() {
            let pin = self.pin_mut(pin_id);
            if pin.node == id {
                pin.node = replacement.expect("erasing the only page");
                pin.y = 0;
                pin.x = 0;
            }
        }

        self.unlink(id);
        self.destroy_node_ext(id, mode, true);
    }
}

/// Create a page node in a pool. Returns the node id and its accounting size.
fn create_page_ext(
    pool: &mut MemoryPool,
    cap: Capacity,
    exact_size: bool,
    serial: &mut u64,
) -> Result<(NodeId, usize), PageError> {
    let layout = Page::layout(cap);
    if layout.total_size > size::MAX_PAGE_SIZE as usize {
        return Err(PageError::OutOfSize);
    }

    let pooled = !exact_size && layout.total_size <= std_size();
    let (page, item_size, owned) = if pooled {
        let size = std_size();
        let memory = pool
            .pages
            .pop()
            .and_then(IdlePage::into_zeroed)
            .or_else(|| PageAlloc::alloc(size, PAGE_SIZE_MIN))
            .ok_or(PageError::OutOfMemory)?;

        // SAFETY: both paths supply an aligned standard-size allocation
        // with at least `layout.total_size` zeroed bytes.
        let page = unsafe { Page::init_buf(size::OffsetBuf::init(memory.as_ptr()), layout) };
        (page, size, Owned::Pool)
    } else {
        let page = Page::init(cap)?;
        (page, layout.total_size, Owned::Heap)
    };

    let id = pool.alloc_node(Data::Resident(page), *serial, owned);
    pool.node_mut(id).page().size.rows = 0;
    *serial += 1;
    Ok((id, item_size))
}

/// How to handle pool policy when destroying a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestroyMode {
    /// Decommit the item and keep it for reuse.
    Reclaim,
    /// Zero resident items for reuse; keep discarded items cold.
    Retain,
    /// Free the item without restoring compressed backing.
    Release,
}

impl PageList {
    fn destroy_node(&mut self, id: NodeId) {
        self.destroy_node_ext(id, DestroyMode::Reclaim, true);
    }

    fn destroy_node_ext(&mut self, id: NodeId, mode: DestroyMode, account: bool) {
        let mut node = self.pool.take_node(id).expect("invalid node id");

        if account {
            self.page_size = self.page_size.saturating_sub(match node.owned {
                Owned::Pool => std_size(),
                Owned::Heap => node.raw_len(),
            });
        }

        let keep_in_pool = node.owned == Owned::Pool
            && mode != DestroyMode::Release
            && self.pool.pages.len() < PAGE_PREHEAT;
        let compressed = node.is_compressed();
        let mut page = node.take_page();
        if keep_in_pool {
            let memory = std::ptr::NonNull::new(page.memory).expect("missing page backing");
            let len = Page::layout(page.capacity).total_size;
            // Compressed pages already discarded this prefix. Leave it alone
            // until checkout, even when the caller would retain a live page.
            // SAFETY: only resident pages reach discard and own this prefix.
            let discarded = if compressed
                || (mode == DestroyMode::Reclaim && unsafe { PageAlloc::discard(memory, len) })
            {
                len
            } else {
                // SAFETY: retained pages and failed discards remain writable.
                unsafe { memory.as_ptr().write_bytes(0, len) };
                0
            };
            self.pool.pages.push(IdlePage { memory, discarded });
        } else {
            free_page_alloc(&mut page, node.owned);
        }

        self.pool.free_node(id);
    }
}

/// Runtime-configurable byte and line limits for a page list.
#[derive(Debug, Clone, Copy)]
struct Limits {
    bytes: Limit,
    lines: Limit,
}

/// One limit dimension.
#[derive(Debug, Clone, Copy)]
struct Limit {
    /// The configured maximum, or `usize::MAX` when unlimited.
    explicit: usize,
    /// The minimum valid maximum for the current page list size.
    min: usize,
}

/// Which limit to inspect or enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKey {
    /// Page backing-memory bytes.
    Bytes,
    /// Physical scrollback rows.
    Lines,
}

impl Limits {
    fn init(cols: CellCountInt, rows: CellCountInt) -> Self {
        Self {
            bytes: Limit {
                explicit: usize::MAX,
                min: min_max_size(cols, rows),
            },
            lines: Limit {
                explicit: usize::MAX,
                min: min_max_lines(cols),
            },
        }
    }

    fn set(&mut self, key: LimitKey, value: Option<usize>) {
        let value = value.unwrap_or(usize::MAX);
        match key {
            LimitKey::Bytes => self.bytes.explicit = value,
            LimitKey::Lines => self.lines.explicit = value,
        }
    }

    fn resize(&mut self, cols: CellCountInt, rows: CellCountInt) {
        self.bytes.min = min_max_size(cols, rows);
        self.lines.min = min_max_lines(cols);
    }

    fn max(&self, key: LimitKey) -> usize {
        match key {
            LimitKey::Bytes => self.bytes.explicit.max(self.bytes.min),
            LimitKey::Lines => self.lines.explicit.max(self.lines.min),
        }
    }

    fn exceeded(&self, list: &PageList, key: LimitKey) -> bool {
        match key {
            LimitKey::Bytes => list.page_size > self.max(LimitKey::Bytes),
            LimitKey::Lines => {
                list.total_rows > usize::from(list.rows)
                    && list.total_rows - usize::from(list.rows) > self.max(LimitKey::Lines)
            }
        }
    }

    fn enforce(&self, list: &mut PageList, key: LimitKey, mode: DestroyMode) {
        if !self.exceeded(list, key) {
            return;
        }
        if list.total_rows <= usize::from(list.rows) {
            return;
        }

        let mut removed = 0usize;
        while self.exceeded(list, key) {
            let Some(first) = list.first else {
                break;
            };
            if Some(first) == Some(list.get_top_left(Tag::Active).node) {
                break;
            }

            if removed == 0 {
                list.page_compression.mark_activity();
            }

            let first_rows = list.node_rows(first);
            for id in list.tracked_pins.clone() {
                let pin = list.pin_mut(id);
                if pin.node == first {
                    pin.garbage = true;
                }
            }

            list.erase_page(first, mode);
            list.total_rows = list.total_rows.saturating_sub(first_rows);
            removed += first_rows;
        }

        if removed > 0 {
            list.fixup_viewport(removed);
        }
    }
}

/// The minimum byte limit for the current viewport size.
fn min_max_size(cols: CellCountInt, rows: CellCountInt) -> usize {
    let cap = initial_capacity(cols);
    let pages_exact = if cap.rows >= rows {
        1
    } else {
        usize::from(rows).div_ceil(usize::from(cap.rows))
    };
    let pages = pages_exact + 1;
    std_size() * pages
}

/// The minimum line limit for a column count.
fn min_max_lines(cols: CellCountInt) -> usize {
    usize::from(initial_capacity(cols).rows)
}

const GROW_HINT_PAGES: usize = 3;

/// A remembered page capacity need.
#[derive(Debug, Clone, Copy)]
struct GrowHint {
    need: Capacity,
    used: GrowHintUsed,
}

/// Which capacity dimensions a page used.
#[derive(Debug, Clone, Copy)]
struct GrowHintUsed {
    styles: bool,
    grapheme_bytes: bool,
    string_bytes: bool,
    hyperlink_bytes: bool,
    hyperlink_cells: bool,
}

impl GrowHintUsed {
    const ALL: Self = Self {
        styles: true,
        grapheme_bytes: true,
        string_bytes: true,
        hyperlink_bytes: true,
        hyperlink_cells: true,
    };

    const fn from_usage(usage: page::Usage) -> Self {
        Self {
            styles: usage.styles.used > 0,
            grapheme_bytes: usage.grapheme_bytes.used > 0,
            string_bytes: usage.string_bytes.used > 0,
            hyperlink_bytes: usage.hyperlink_set.used > 0,
            hyperlink_cells: usage.hyperlink_map.used > 0,
        }
    }
}

/// Page-list-owned state for incremental compression.
#[derive(Debug, Clone, Copy, Default)]
struct IncrementalCompressionState {
    did_compress: bool,
    verifying: bool,
    activity_serial: u64,
    last_serial: Option<u64>,
    next_serial: u64,
    resume: Option<CompressionIterator>,
}

impl IncrementalCompressionState {
    const fn mark_activity(&mut self) {
        self.activity_serial = self.activity_serial.wrapping_add(1);
    }

    fn reset(&mut self) {
        let activity_serial = self.activity_serial;
        *self = Self {
            activity_serial,
            ..Self::default()
        };
    }
}

/// Result of one incremental compression step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncrementalCompressionResult {
    /// Strict retained-mapping reclamation is unavailable.
    Unsupported,
    /// More work remains.
    Pending,
    /// A complete verification pass compressed zero pages.
    Complete,
}

/// Compression mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionMode {
    /// Perform one bounded step.
    Incremental,
    /// Perform steps until complete.
    Drain,
    /// Visit every eligible page once.
    Full,
}

/// The total number of rows represented by this page list.
impl PageList {
    /// Read a tracked pin value.
    pub fn pin_get(&self, id: PinId) -> Pin {
        self.pool.pins[id.0].expect("invalid pin id")
    }

    /// Mutably access a tracked pin value.
    pub fn pin_mut(&mut self, id: PinId) -> &mut Pin {
        self.pool.pins[id.0].as_mut().expect("invalid pin id")
    }

    /// The internal viewport pin id.
    pub const fn viewport_pin(&self) -> PinId {
        self.viewport_pin
    }

    /// The total number of pages in the list.
    pub fn total_pages(&self) -> usize {
        let mut count = 0usize;
        let mut current = self.first;
        while let Some(id) = current {
            count += 1;
            current = self.node(id).next;
        }
        count
    }

    /// Collect the live node ids in list order.
    pub fn live_nodes(&self) -> Vec<NodeId> {
        let mut result = Vec::new();
        let mut current = self.first;
        while let Some(id) = current {
            result.push(id);
            current = self.node(id).next;
        }
        result
    }

    /// Recompute the total row count by traversing the list.
    pub fn total_rows(&self) -> usize {
        let mut rows = 0usize;
        let mut current = self.first;
        while let Some(id) = current {
            rows += self.node_rows(id);
            current = self.node(id).next;
        }
        rows
    }
}

/// A partial port helper: downstream code that needs the raw current
/// [`Capacity`] of a node without restoring it.
pub fn capacity_of(list: &PageList, id: NodeId) -> Capacity {
    list.node_capacity(id)
}

/// A cell address in a page list.
///
/// The row and cell pointers stay valid as long as the page memory does.
pub struct Cell {
    /// The node containing the cell.
    pub node: NodeId,
    /// The row containing the cell.
    pub row: *mut Row,
    /// The cell itself.
    pub cell: *mut PageCell,
    /// The row index within the node's page.
    pub row_idx: CellCountInt,
    /// The column index within the row.
    pub col_idx: CellCountInt,
}

impl Cell {
    /// True if the page or row is marked dirty.
    pub fn is_dirty(&self, list: &mut PageList) -> bool {
        list.page(self.node).dirty || unsafe { (*self.row).dirty() }
    }

    /// The style of this cell.
    pub fn style(&self, list: &mut PageList) -> style::Style {
        let style_id = unsafe { (*self.cell).style_id() };
        if style_id == style::DEFAULT_ID {
            return style::Style::default();
        }
        let page = list.page(self.node);
        // SAFETY: the style ID came from this page's style set.
        unsafe { *page.styles.get(page.memory, style_id) }
    }

    /// The screen point for this cell.
    pub fn screen_point(&self, list: &PageList) -> Point {
        let mut y = u32::from(self.row_idx);
        let mut current = self.node;
        while let Some(prev) = list.node(current).prev {
            y += list.node_rows(prev) as u32;
            current = prev;
        }
        Point::Screen(Coordinate { x: self.col_idx, y })
    }
}

impl PageList {
    /// Get the top-left pin for a reference tag.
    pub fn get_top_left(&self, tag: Tag) -> Pin {
        match tag {
            Tag::Screen | Tag::History => Pin::new(self.first.expect("empty page list")),

            Tag::Viewport => match self.viewport {
                Viewport::Active => self.get_top_left(Tag::Active),
                Viewport::Top => self.get_top_left(Tag::Screen),
                Viewport::Pin => self.pin_get(self.viewport_pin),
            },

            Tag::Active => {
                let mut rem = usize::from(self.rows);
                let mut current = self.last;
                while let Some(id) = current {
                    let node_rows = self.node_rows(id);
                    if rem <= node_rows {
                        return Pin::at(id, 0, (node_rows - rem) as CellCountInt);
                    }
                    rem -= node_rows;
                    current = self.node(id).prev;
                }
                unreachable!("active area does not fit in the page list")
            }
        }
    }

    /// Get the bottom-right pin for a reference tag.
    pub fn get_bottom_right(&self, tag: Tag) -> Option<Pin> {
        match tag {
            Tag::Screen | Tag::Active => {
                let id = self.last?;
                Some(Pin::at(
                    id,
                    (self.node_cols(id) - 1) as CellCountInt,
                    (self.node_rows(id) - 1) as CellCountInt,
                ))
            }

            Tag::Viewport => {
                let br = self.get_top_left(Tag::Viewport);
                let br = self.pin_down(br, usize::from(self.rows) - 1)?;
                Some(Pin::at(
                    br.node,
                    (self.node_cols(br.node) - 1) as CellCountInt,
                    br.y,
                ))
            }

            Tag::History => {
                let br = self.pin_up(self.get_top_left(Tag::Active), 1)?;
                Some(Pin::at(
                    br.node,
                    (self.node_cols(br.node) - 1) as CellCountInt,
                    br.y,
                ))
            }
        }
    }

    /// Convert a point to a pin, returning null when it is out of bounds.
    pub fn pin(&self, pt: Point) -> Option<Pin> {
        let coord = pt.coord();
        if coord.x >= self.cols {
            return None;
        }

        let mut p = self.pin_down(self.get_top_left(pt.tag()), coord.y as usize)?;
        if usize::from(coord.x) >= self.node_cols(p.node) {
            return None;
        }
        p.x = coord.x;
        Some(p)
    }

    /// Convert a pin to a point in the given reference tag.
    pub fn point_from_pin(&self, tag: Tag, pin: Pin) -> Option<Point> {
        let tl = self.get_top_left(tag);

        let y: u32 = if pin.node == tl.node {
            if tl.y > pin.y {
                return None;
            }
            u32::from(pin.y - tl.y)
        } else {
            let mut coord: u32 = (self.node_rows(tl.node) - usize::from(tl.y))
                .try_into()
                .ok()?;
            let mut current = self.node(tl.node).next;
            loop {
                let id = current?;
                if id == pin.node {
                    coord = coord.checked_add(u32::from(pin.y))?;
                    break;
                }
                coord = coord.checked_add(self.node_rows(id) as u32)?;
                current = self.node(id).next;
            }
            coord
        };

        let coord = Coordinate { x: pin.x, y };
        Some(match tag {
            Tag::Active => Point::Active(coord),
            Tag::Viewport => Point::Viewport(coord),
            Tag::Screen => Point::Screen(coord),
            Tag::History => Point::History(coord),
        })
    }

    /// Get the cell at a point.
    pub fn get_cell(&mut self, pt: Point) -> Option<Cell> {
        let pin = self.pin(pt)?;
        let rac = self
            .page(pin.node)
            .get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
        Some(Cell {
            node: pin.node,
            row: rac.row,
            cell: rac.cell,
            row_idx: pin.y,
            col_idx: pin.x,
        })
    }

    /// Return the boundaries for a semantic content region starting at `at`.
    ///
    /// `at` must be the first row of a prompt. The returned range covers the
    /// requested content type and stops at the next prompt or the end of the
    /// screen. Returns `None` when no content of the requested type exists in
    /// the region.
    ///
    /// This is the Rust equivalent of
    /// `PageList.highlightSemanticContent`.
    pub fn highlight_semantic_content(
        &mut self,
        at: Pin,
        content: page::SemanticContent,
    ) -> Option<highlight::Untracked> {
        let end = {
            let mut it = self.pin_prompt_iterator(at, Direction::RightDown, None);
            let first = it.next(self).expect("invalid highlight start pin");
            debug_assert_eq!(first.y, at.y);

            match it.next(self) {
                Some(next) => match self.pin_up(next, 1) {
                    Some(mut prev) => {
                        prev.x = (self.node_cols(prev.node) - 1) as CellCountInt;
                        prev
                    }
                    None => next,
                },
                None => self
                    .get_bottom_right(Tag::Screen)
                    .expect("empty screen for highlight"),
            }
        };

        match content {
            page::SemanticContent::Prompt => {
                let mut result = highlight::Untracked {
                    start: at.left(usize::from(at.x)),
                    end: at,
                };

                let mut it = self.pin_cell_iterator(at, Direction::RightDown, Some(end));
                while let Some(pin) = it.next(self) {
                    let rac = self.pin_row_and_cell(pin);
                    match unsafe { (*rac.cell).semantic_content() } {
                        page::SemanticContent::Prompt | page::SemanticContent::Input => {
                            result.end = pin;
                        }
                        page::SemanticContent::Output => break,
                    }
                }

                Some(result)
            }

            page::SemanticContent::Input => {
                let mut result = highlight::Untracked { start: at, end: at };

                let mut it = self.pin_cell_iterator(at, Direction::RightDown, Some(end));
                let mut found = false;
                while let Some(pin) = it.next(self) {
                    let rac = self.pin_row_and_cell(pin);
                    match unsafe { (*rac.cell).semantic_content() } {
                        page::SemanticContent::Prompt => {}
                        page::SemanticContent::Input => {
                            result.start = pin;
                            result.end = pin;
                            found = true;
                            break;
                        }
                        page::SemanticContent::Output => return None,
                    }
                }
                if !found {
                    return None;
                }

                while let Some(pin) = it.next(self) {
                    let rac = self.pin_row_and_cell(pin);
                    match unsafe { (*rac.cell).semantic_content() } {
                        page::SemanticContent::Prompt => {}
                        page::SemanticContent::Output => break,
                        page::SemanticContent::Input => result.end = pin,
                    }
                }

                Some(result)
            }

            page::SemanticContent::Output => {
                let mut result = highlight::Untracked { start: at, end: at };

                let mut it = self.pin_cell_iterator(at, Direction::RightDown, Some(end));
                let mut found = false;
                while let Some(pin) = it.next(self) {
                    let rac = self.pin_row_and_cell(pin);
                    let cell = unsafe { &*rac.cell };
                    match cell.semantic_content() {
                        page::SemanticContent::Prompt | page::SemanticContent::Input => {}
                        page::SemanticContent::Output => {
                            if !cell.has_text() {
                                continue;
                            }
                            result.start = pin;
                            result.end = pin;
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    return None;
                }

                while let Some(pin) = it.next(self) {
                    let rac = self.pin_row_and_cell(pin);
                    let cell = unsafe { &*rac.cell };
                    match cell.semantic_content() {
                        page::SemanticContent::Prompt | page::SemanticContent::Input => break,
                        page::SemanticContent::Output => {
                            if cell.has_text() {
                                result.end = pin;
                            }
                        }
                    }
                }

                Some(result)
            }
        }
    }

    /// The row and cell at a pin.
    pub fn pin_row_and_cell(&mut self, pin: Pin) -> page::RowAndCell {
        self.page(pin.node)
            .get_row_and_cell(usize::from(pin.x), usize::from(pin.y))
    }

    /// Read the cell at `pin`.
    pub fn pin_cell(&mut self, pin: Pin) -> PageCell {
        self.pin_cells(pin, CellSubset::Left)
            .last()
            .copied()
            .unwrap_or_default()
    }

    /// The cells of the row containing a pin.
    pub fn pin_cells(&mut self, pin: Pin, subset: CellSubset) -> &mut [PageCell] {
        let x = usize::from(pin.x);
        // The page is borrowed mutably for the life of the returned slice, so
        // the cells cannot be aliased by another safe reference.
        let all = self.page(pin.node).cells_mut(usize::from(pin.y));
        match subset {
            CellSubset::All => all,
            CellSubset::Left => &mut all[..=x],
            CellSubset::Right => &mut all[x..],
        }
    }

    /// The grapheme codepoints for a cell.
    ///
    /// # Safety
    ///
    /// `cell` must have been obtained from this pin's page.
    pub unsafe fn pin_grapheme(&mut self, pin: Pin, cell: *const PageCell) -> Option<&[u32]> {
        // SAFETY: the caller guarantees `cell` belongs to this pin's page.
        unsafe { self.page(pin.node).lookup_grapheme(cell) }
    }

    /// The style for a cell belonging to a pin.
    ///
    /// # Safety
    ///
    /// `cell` must have been obtained from this pin's page.
    pub unsafe fn pin_style(&mut self, pin: Pin, cell: *const PageCell) -> style::Style {
        let style_id = unsafe { (*cell).style_id() };
        if style_id == style::DEFAULT_ID {
            return style::Style::default();
        }
        let page = self.page(pin.node);
        // SAFETY: the style ID came from this page's set.
        unsafe { *page.styles.get(page.memory, style_id) }
    }

    /// True if the pin's page or row is dirty.
    pub fn pin_is_dirty(&mut self, pin: Pin) -> bool {
        let page = self.page(pin.node);
        if page.dirty {
            return true;
        }
        unsafe { (*page.get_row(usize::from(pin.y))).dirty() }
    }

    /// Mark the pin's row dirty.
    pub fn pin_mark_dirty(&mut self, pin: Pin) {
        let page = self.page(pin.node);
        unsafe { (*page.get_row(usize::from(pin.y))).set_dirty(true) };
    }

    /// Return the pin for a tracked pin slot.
    pub fn tracked_pin(&self, id: PinId) -> Pin {
        self.pin_get(id)
    }

    /// Convert a pin to a tracked pin.
    pub fn track_pin(&mut self, pin: Pin) -> PinId {
        debug_assert!(self.pin_is_valid(pin));
        let id = self.pool.alloc_pin(pin);
        self.tracked_pins.push(id);
        id
    }

    /// Untrack a previously tracked pin.
    pub fn untrack_pin(&mut self, id: PinId) {
        assert!(id != self.viewport_pin);
        if let Some(pos) = self.tracked_pins.iter().position(|&v| v == id) {
            self.tracked_pins.swap_remove(pos);
            self.pool.free_pin(id);
        }
    }

    /// The number of tracked pins, including the viewport pin.
    pub const fn count_tracked_pins(&self) -> usize {
        self.tracked_pins.len()
    }

    /// The tracked pin ids. The slice is invalidated by modification.
    pub fn tracked_pins(&self) -> &[PinId] {
        &self.tracked_pins
    }

    /// The tracked pin values in insertion order.
    pub fn tracked_pin_values(&self) -> Vec<Pin> {
        self.tracked_pins
            .iter()
            .map(|&id| self.pin_get(id))
            .collect()
    }

    /// Check that a pin points to a live, in-bounds coordinate.
    pub fn pin_is_valid(&self, pin: Pin) -> bool {
        let mut current = self.first;
        while let Some(id) = current {
            if id == pin.node {
                return usize::from(pin.y) < self.node_rows(id)
                    && usize::from(pin.x) < self.node_cols(id);
            }
            current = self.node(id).next;
        }
        false
    }

    /// True if a node id and serial still identify the same live page.
    pub fn node_is_valid(&self, target: NodeId, serial: u64) -> bool {
        if serial < self.page_serial_epoch {
            return false;
        }
        let mut current = self.first;
        while let Some(id) = current {
            if id == target {
                return self.node(id).serial == serial;
            }
            current = self.node(id).next;
        }
        false
    }

    /// True if the pin is within the active area.
    pub fn pin_is_active(&self, pin: Pin) -> bool {
        let active = self.get_top_left(Tag::Active);
        if pin.node == active.node {
            return pin.y >= active.y;
        }
        let mut current = self.node(active.node).next;
        while let Some(id) = current {
            if id == pin.node {
                return true;
            }
            current = self.node(id).next;
        }
        false
    }

    /// True if the pin is at the top of the scrollback.
    pub fn pin_is_top(&self, pin: Pin) -> bool {
        pin.y == 0 && Some(pin.node) == self.first
    }

    /// True if `self` occurs before `other`.
    pub fn pin_before(&self, this: Pin, other: Pin) -> bool {
        if this.node == other.node {
            return (this.y, this.x) < (other.y, other.x);
        }
        let mut current = self.node(this.node).next;
        while let Some(id) = current {
            if id == other.node {
                return true;
            }
            current = self.node(id).next;
        }
        false
    }

    /// True if this pin is between the top and bottom pins, inclusive.
    pub fn pin_is_between(&self, pin: Pin, top: Pin, bottom: Pin) -> bool {
        if pin.node == top.node {
            if pin.y < top.y {
                return false;
            }
            if pin.y > top.y {
                return if pin.node == bottom.node {
                    pin.y <= bottom.y
                } else {
                    true
                };
            }
            if pin.x < top.x {
                return false;
            }
        }

        if pin.node == bottom.node {
            if pin.y > bottom.y {
                return false;
            }
            if pin.y < bottom.y {
                return true;
            }
            return pin.x <= bottom.x;
        }

        if top.node == bottom.node {
            return false;
        }
        let mut current = self.node(top.node).next;
        while let Some(id) = current {
            if id == bottom.node {
                break;
            }
            if id == pin.node {
                return true;
            }
            current = self.node(id).next;
        }
        false
    }

    /// Resolve the OSC 66 cell at `pin` to its complete block geometry.
    ///
    /// This is the common resolver used by rendering and editing. It hides
    /// whether the cell is a complete-block anchor, a continuation, or a
    /// self-describing part cell.
    pub fn text_block_cell_info(&mut self, pin: Pin) -> Option<TextBlockCellInfo> {
        let cols = self.node_cols(pin.node);
        if usize::from(pin.x) >= cols {
            return None;
        }
        let cell = {
            let page = self.page(pin.node);
            page.get_cells_at(usize::from(pin.y))[usize::from(pin.x)]
        };
        if !cell.is_text_block() {
            return None;
        }

        if let Some(meta) = {
            let page = self.page(pin.node);
            let cell_ptr = page
                .get_row_and_cell(usize::from(pin.x), usize::from(pin.y))
                .cell;
            // SAFETY: the pointer belongs to this page.
            unsafe { page.lookup_text_block_meta(cell_ptr) }
        } {
            // Every part cell stores its own bounded text payload and
            // geometry, so rows or columns can be split away from the original
            // piece anchor without losing the character.
            return Some(TextBlockCellInfo {
                anchor: pin,
                anchor_cell: cell,
                layout: meta.layout,
                x: u16::from(meta.x),
                y: u16::from(meta.y),
                part: Some(meta.part),
                self_contained: true,
            });
        }

        if let Some(layout) = cell.text_block() {
            return Some(TextBlockCellInfo {
                anchor: pin,
                anchor_cell: cell,
                layout,
                x: 0,
                y: 0,
                part: None,
                self_contained: false,
            });
        }

        let (dx, dy) = cell.text_block_offset()?;
        if dx > pin.x {
            return None;
        }
        let mut anchor = self.pin_up(pin, usize::from(dy))?;
        anchor.x = pin.x - dx;
        let anchor_cell = {
            let page = self.page(anchor.node);
            page.get_cells_at(usize::from(anchor.y))[usize::from(anchor.x)]
        };
        let layout = anchor_cell.text_block()?;
        if dx >= layout.columns() || dy > u16::from(layout.scale) {
            return None;
        }
        Some(TextBlockCellInfo {
            anchor,
            anchor_cell,
            layout,
            x: dx,
            y: dy,
            part: None,
            self_contained: false,
        })
    }

    /// The contiguous visible cells of the text block at `x` in `pin`'s row.
    ///
    /// `offset` is the cell's position in the complete block, not an offset
    /// from the storage anchor, so parts and re-anchored cells resolve the
    /// same way as complete blocks.
    pub fn text_block_span(&mut self, pin: Pin, x: CellCountInt) -> Option<TextBlockSpan> {
        let mut start = pin;
        start.x = x;
        let info = self.text_block_cell_info(start)?;

        let text_of = |list: &mut Self, _p: Pin, info: &TextBlockCellInfo| -> Vec<u32> {
            let mut text = Vec::new();
            let anchor = info.anchor;
            let page = list.page(anchor.node);
            let cell = page.get_cells_at(usize::from(anchor.y))[usize::from(anchor.x)];
            text.push(cell.codepoint());
            if cell.has_grapheme() {
                let ptr = page
                    .get_row_and_cell(usize::from(anchor.x), usize::from(anchor.y))
                    .cell;
                // SAFETY: the pointer belongs to this page.
                if let Some(tail) = unsafe { page.lookup_grapheme(ptr) } {
                    text.extend_from_slice(tail);
                }
            }
            text
        };

        let reference_text = text_of(self, start, &info);
        let same_run = |list: &mut Self, p: Pin, candidate: &TextBlockCellInfo| -> bool {
            if !candidate.layout.same_cell_params(info.layout) || candidate.y != info.y {
                return false;
            }
            if candidate.anchor.eql(info.anchor) {
                return true;
            }
            // Separately drawn pieces form one character when their text and
            // layout match; their part rectangles may differ.
            text_of(list, p, candidate) == reference_text
        };

        let mut columns = x..x + 1;
        let mut expected = info.x;
        let mut left = usize::from(x);
        while left > 0 && expected > 0 {
            let mut p = pin;
            p.x = (left - 1) as CellCountInt;
            let Some(candidate) = self.text_block_cell_info(p) else {
                break;
            };
            if candidate.x + 1 != expected || !same_run(self, p, &candidate) {
                break;
            }
            expected = candidate.x;
            left -= 1;
            columns.start = left as CellCountInt;
        }

        let mut expected = info.x + 1;
        let mut right = usize::from(x) + 1;
        let cols = self.node_cols(pin.node);
        while right < cols && expected < info.layout.columns() {
            let mut p = pin;
            p.x = right as CellCountInt;
            let Some(candidate) = self.text_block_cell_info(p) else {
                break;
            };
            if candidate.x != expected || !same_run(self, p, &candidate) {
                break;
            }
            expected += 1;
            right += 1;
            columns.end = right as CellCountInt;
        }

        let (anchor, anchor_cell, grapheme) = if info.self_contained {
            let mut text = Vec::new();
            let anchor = info.anchor;
            let page = self.page(anchor.node);
            let cell = page.get_cells_at(usize::from(anchor.y))[usize::from(anchor.x)];
            if cell.has_grapheme() {
                let ptr = page
                    .get_row_and_cell(usize::from(anchor.x), usize::from(anchor.y))
                    .cell;
                // SAFETY: the pointer belongs to this page.
                if let Some(tail) = unsafe { page.lookup_grapheme(ptr) } {
                    text.extend_from_slice(tail);
                }
            }
            (anchor, cell, text)
        } else {
            let page = self.page(info.anchor.node);
            let cell = info.anchor_cell;
            let mut text = Vec::new();
            if cell.has_grapheme() {
                let ptr = page
                    .get_row_and_cell(usize::from(info.anchor.x), usize::from(info.anchor.y))
                    .cell;
                // SAFETY: the pointer belongs to this page.
                if let Some(tail) = unsafe { page.lookup_grapheme(ptr) } {
                    text.extend_from_slice(tail);
                }
            }
            (info.anchor, cell, text)
        };

        Some(TextBlockSpan {
            columns,
            offset: (info.x, info.y),
            layout: info.layout,
            anchor,
            raw_anchor: anchor_cell,
            grapheme,
        })
    }

    /// Move a pin down `n` rows, or return null at the end.
    pub fn pin_down(&self, pin: Pin, n: usize) -> Option<Pin> {
        match self.pin_down_overflow(pin, n) {
            PinOverflow::Offset(pin) => Some(pin),
            PinOverflow::Overflow { .. } => None,
        }
    }

    /// Move a pin up `n` rows, or return null at the start.
    pub fn pin_up(&self, pin: Pin, n: usize) -> Option<Pin> {
        match self.pin_up_overflow(pin, n) {
            PinOverflow::Offset(pin) => Some(pin),
            PinOverflow::Overflow { .. } => None,
        }
    }

    /// Move a pin down `n` rows, reporting overflow.
    pub fn pin_down_overflow(&self, pin: Pin, n: usize) -> PinOverflow {
        let rows = self.node_rows(pin.node) - (usize::from(pin.y) + 1);
        if n <= rows {
            return PinOverflow::Offset(Pin {
                node: pin.node,
                y: pin.y + n as CellCountInt,
                x: pin.x,
                garbage: false,
            });
        }

        let mut current = pin.node;
        let mut left = n - rows;
        loop {
            let Some(next) = self.node(current).next else {
                let rows = self.node_rows(current);
                return PinOverflow::Overflow {
                    end: Pin::at(
                        current,
                        ((usize::from(pin.x)).min(self.node_cols(current) - 1)) as CellCountInt,
                        (rows - 1) as CellCountInt,
                    ),
                    remaining: left,
                };
            };
            current = next;
            let rows = self.node_rows(current);
            if left <= rows {
                return PinOverflow::Offset(Pin::at(
                    current,
                    ((usize::from(pin.x)).min(self.node_cols(current) - 1)) as CellCountInt,
                    (left - 1) as CellCountInt,
                ));
            }
            left -= rows;
        }
    }

    /// Move a pin up `n` rows, reporting overflow.
    pub fn pin_up_overflow(&self, pin: Pin, n: usize) -> PinOverflow {
        if n <= usize::from(pin.y) {
            return PinOverflow::Offset(Pin {
                node: pin.node,
                y: pin.y - n as CellCountInt,
                x: pin.x,
                garbage: false,
            });
        }

        let mut current = pin.node;
        let mut left = n - usize::from(pin.y);
        loop {
            let Some(prev) = self.node(current).prev else {
                return PinOverflow::Overflow {
                    end: Pin::at(
                        current,
                        ((usize::from(pin.x)).min(self.node_cols(current) - 1)) as CellCountInt,
                        0,
                    ),
                    remaining: left,
                };
            };
            current = prev;
            let rows = self.node_rows(current);
            if left <= rows {
                return PinOverflow::Offset(Pin::at(
                    current,
                    ((usize::from(pin.x)).min(self.node_cols(current) - 1)) as CellCountInt,
                    (rows - left) as CellCountInt,
                ));
            }
            left -= rows;
        }
    }

    /// Move a pin right `n` columns, clamping at the row's final cell.
    pub fn pin_right_clamp(&self, pin: Pin, n: CellCountInt) -> Pin {
        let max = (self.node_cols(pin.node) - 1) as CellCountInt;
        Pin {
            x: pin.x.saturating_add(n).min(max),
            ..pin
        }
    }

    /// Move a pin left `n` columns, clamping at the row's first cell.
    pub const fn pin_left_clamp(&self, pin: Pin, n: CellCountInt) -> Pin {
        Pin {
            x: pin.x.saturating_sub(n),
            ..pin
        }
    }

    /// Move a pin left `n` cells, wrapping across rows.
    pub fn pin_left_wrap(&self, pin: Pin, n: usize) -> Option<Pin> {
        let mut result = pin;
        let mut remaining = n;
        while remaining > usize::from(result.x) {
            remaining -= usize::from(result.x) + 1;
            result = self.pin_up(result, 1)?;
            result.x = (self.node_cols(result.node) - 1) as CellCountInt;
        }
        result.x -= remaining as CellCountInt;
        Some(result)
    }

    /// Move a pin right `n` cells, wrapping across rows.
    pub fn pin_right_wrap(&self, pin: Pin, n: usize) -> Option<Pin> {
        let mut result = pin;
        let mut remaining = n;
        loop {
            let row_remaining = self.node_cols(result.node) - usize::from(result.x) - 1;
            if remaining <= row_remaining {
                result.x += remaining as CellCountInt;
                return Some(result);
            }
            remaining -= row_remaining + 1;
            result = self.pin_down(result, 1)?;
            result.x = 0;
        }
    }

    /// Give a live node a fresh generation before an in-place layout change.
    pub fn invalidate_node_layout(&mut self, id: NodeId) {
        self.node_mut(id).serial = self.page_serial;
        self.page_serial += 1;
    }
}

/// The result of a pin movement that may overflow the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinOverflow {
    /// The pin moved successfully.
    Offset(Pin),
    /// The movement left the list; `end` is the clamped endpoint.
    Overflow {
        /// The closest valid pin.
        end: Pin,
        /// Rows remaining after reaching the endpoint.
        remaining: usize,
    },
}

/// A scrollbar state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollbar {
    /// Total size of the scrollable area.
    pub total: usize,
    /// Offset into the total area of the viewport.
    pub offset: usize,
    /// Length of the visible area.
    pub len: usize,
}

impl Scrollbar {
    /// A zero-sized scrollbar.
    pub const ZERO: Self = Self {
        total: 0,
        offset: 0,
        len: 0,
    };

    /// Compare two scrollbar states.
    pub fn eql(self, other: Self) -> bool {
        self == other
    }
}

impl Default for Scrollbar {
    fn default() -> Self {
        Self::ZERO
    }
}

impl PageList {
    /// Return the scrollbar state for this page list.
    pub fn scrollbar(&mut self) -> Scrollbar {
        if self.limits.bytes.explicit == 0 {
            return Scrollbar {
                total: usize::from(self.rows),
                offset: 0,
                len: usize::from(self.rows),
            };
        }

        Scrollbar {
            total: self.total_rows,
            offset: self.viewport_row_offset(),
            len: usize::from(self.rows),
        }
    }

    fn viewport_row_offset(&mut self) -> usize {
        match self.viewport {
            Viewport::Top => 0,
            Viewport::Active => self.total_rows - usize::from(self.rows),
            Viewport::Pin => {
                if let Some(cached) = self.viewport_pin_row_offset {
                    return cached;
                }
                let pin = self.pin_get(self.viewport_pin);
                let offset = self
                    .compute_pin_row_offset(pin)
                    .expect("invalid viewport pin");
                self.viewport_pin_row_offset = Some(offset);
                offset
            }
        }
    }

    fn fixup_viewport(&mut self, removed: usize) {
        self.pin_mut(self.viewport_pin).garbage = false;

        match self.viewport {
            Viewport::Active => {}
            Viewport::Pin => {
                if self.pin_is_active(self.pin_get(self.viewport_pin)) {
                    self.viewport = Viewport::Active;
                } else if let Some(offset) = self.viewport_pin_row_offset.as_mut() {
                    if *offset < removed {
                        self.viewport = Viewport::Top;
                    } else {
                        *offset -= removed;
                    }
                }
            }
            Viewport::Top => {
                if self.pin_is_active(Pin::new(self.first.expect("empty list"))) {
                    self.viewport = Viewport::Active;
                }
            }
        }
    }
}

/// Scroll behaviors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scroll {
    /// Scroll to the active area.
    Active,
    /// Scroll to the top of the scrollback.
    Top,
    /// Scroll to an absolute row from the top.
    Row(usize),
    /// Scroll up (negative) or down (positive) by rows.
    DeltaRow(isize),
    /// Jump by prompts.
    DeltaPrompt(isize),
    /// Scroll to a pin's top-left.
    Pin(Pin),
}

impl PageList {
    /// Scroll the viewport within existing pages.
    pub fn scroll(&mut self, behavior: Scroll) {
        if self.limits.bytes.explicit == 0 {
            self.viewport = Viewport::Active;
            return;
        }

        let before = CompressionIterator::init(self);
        match behavior {
            Scroll::Active => self.viewport = Viewport::Active,
            Scroll::Top => self.viewport = Viewport::Top,
            Scroll::Pin(pin) => {
                if self.pin_is_active(pin) {
                    self.viewport = Viewport::Active;
                } else if self.pin_is_top(pin) {
                    self.viewport = Viewport::Top;
                } else {
                    *self.pin_mut(self.viewport_pin) = pin;
                    self.viewport = Viewport::Pin;
                    self.viewport_pin_row_offset = None;
                }
            }
            Scroll::Row(n) => self.scroll_to_row(n),
            Scroll::DeltaPrompt(n) => self.scroll_prompt(n),
            Scroll::DeltaRow(n) => self.scroll_delta_row(n),
        }
        self.check_compression_viewport(before);
        self.assert_integrity();
    }

    fn scroll_to_row(&mut self, n: usize) {
        if n == 0 {
            self.viewport = Viewport::Top;
            return;
        }
        if n >= self.total_rows - usize::from(self.rows) {
            self.viewport = Viewport::Active;
            return;
        }

        if self.viewport == Viewport::Pin
            && let Some(offset) = self.viewport_pin_row_offset
        {
            let delta = n as isize - offset as isize;
            self.scroll_delta_row(delta);
            return;
        }

        self.viewport_pin_row_offset = Some(n);
        self.viewport = Viewport::Pin;

        let midpoint = self.total_rows / 2;
        if n < midpoint {
            let mut current = self.first;
            let mut rem = n;
            while let Some(id) = current {
                let rows = self.node_rows(id);
                if rem < rows {
                    *self.pin_mut(self.viewport_pin) = Pin::at(id, 0, rem as CellCountInt);
                    return;
                }
                rem -= rows;
                current = self.node(id).next;
            }
        } else {
            let mut current = self.last;
            let mut rem = self.total_rows - n;
            while let Some(id) = current {
                let rows = self.node_rows(id);
                if rem <= rows {
                    *self.pin_mut(self.viewport_pin) = Pin::at(id, 0, (rows - rem) as CellCountInt);
                    return;
                }
                rem -= rows;
                current = self.node(id).prev;
            }
        }

        self.viewport = Viewport::Active;
    }

    fn scroll_delta_row(&mut self, n: isize) {
        let amount = n.unsigned_abs();

        match self.viewport {
            Viewport::Top if n <= 0 => return,
            Viewport::Active if n >= 0 => return,
            Viewport::Pin => {
                let current = self.pin_get(self.viewport_pin);
                if n < 0 {
                    match self.pin_up_overflow(current, amount) {
                        PinOverflow::Offset(pin) => {
                            *self.pin_mut(self.viewport_pin) = pin;
                            if let Some(offset) = self.viewport_pin_row_offset.as_mut() {
                                *offset -= amount;
                            }
                        }
                        PinOverflow::Overflow { .. } => self.viewport = Viewport::Top,
                    }
                } else if n > 0 {
                    match self.pin_down_overflow(current, amount) {
                        PinOverflow::Offset(pin) => {
                            if self.pin_is_active(pin) {
                                self.viewport = Viewport::Active;
                            } else {
                                *self.pin_mut(self.viewport_pin) = pin;
                                if let Some(offset) = self.viewport_pin_row_offset.as_mut() {
                                    *offset += amount;
                                }
                            }
                        }
                        PinOverflow::Overflow { .. } => self.viewport = Viewport::Active,
                    }
                }
                return;
            }
            _ => {}
        }

        let top = self.get_top_left(Tag::Viewport);
        let pin = if n < 0 {
            match self.pin_up_overflow(top, amount) {
                PinOverflow::Offset(pin) => pin,
                PinOverflow::Overflow { end, .. } => end,
            }
        } else {
            match self.pin_down_overflow(top, amount) {
                PinOverflow::Offset(pin) => pin,
                PinOverflow::Overflow { end, .. } => end,
            }
        };

        if self.pin_is_active(pin) {
            self.viewport = Viewport::Active;
            return;
        }
        if self.pin_is_top(pin) {
            self.viewport = Viewport::Top;
            return;
        }

        *self.pin_mut(self.viewport_pin) = pin;
        self.viewport = Viewport::Pin;
        self.viewport_pin_row_offset = None;
    }

    fn scroll_prompt(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let mut remaining = delta.unsigned_abs();

        let tl = self.get_top_left(Tag::Viewport);
        let start = if delta <= 0 {
            match self.pin_up(tl, 1) {
                Some(pin) => pin,
                None => return,
            }
        } else {
            let mut adjusted = match self.pin_down(tl, 1) {
                Some(pin) => pin,
                None => return,
            };
            // A continuation can extend beyond the viewport. Inspect it
            // without restoring cold pages if the jump finds no next prompt.
            let mut decoded = None;
            if self.semantic_prompt_at(tl, &mut decoded) != page::SemanticPrompt::None {
                loop {
                    if self.semantic_prompt_at(adjusted, &mut decoded)
                        != page::SemanticPrompt::PromptContinuation
                    {
                        break;
                    }
                    adjusted = match self.pin_down(adjusted, 1) {
                        Some(pin) => pin,
                        None => break,
                    };
                }
            }
            adjusted
        };

        let direction = if delta > 0 {
            Direction::RightDown
        } else {
            Direction::LeftUp
        };
        let mut it = self.pin_prompt_iterator(start, direction, None);
        let mut prompt = None;
        while let Some(pin) = it.next(self) {
            prompt = Some(pin);
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }

        if let Some(pin) = prompt {
            if self.pin_is_active(pin) {
                self.viewport = Viewport::Active;
            } else {
                *self.pin_mut(self.viewport_pin) = pin;
                self.viewport = Viewport::Pin;
                self.viewport_pin_row_offset = None;
            }
        }
    }
}

/// A contiguous range of rows within one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// The node containing these rows.
    pub node: NodeId,
    /// Start row index (inclusive).
    pub start: CellCountInt,
    /// End row index (exclusive).
    pub end: CellCountInt,
}

impl Chunk {
    /// True if this chunk covers every row in its page.
    pub fn full_page(&self, list: &PageList) -> bool {
        self.start == 0 && usize::from(self.end) == list.node_rows(self.node)
    }

    /// True if this chunk overlaps another.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.node == other.node && self.start.max(other.start) < self.end.min(other.end)
    }

    /// The number of rows in the chunk.
    pub fn len(&self) -> usize {
        usize::from(self.end - self.start)
    }

    /// True if the chunk is empty.
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// Limits for page iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageLimit {
    None,
    Count(usize),
    Row(Pin),
}

/// Iterates row chunks across pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageIterator {
    row: Option<Pin>,
    limit: PageLimit,
    /// Traversal direction.
    pub direction: Direction,
}

impl PageIterator {
    /// An exhausted iterator.
    pub const EMPTY: Self = Self {
        row: None,
        limit: PageLimit::None,
        direction: Direction::RightDown,
    };

    /// Return the next chunk.
    pub fn next(&mut self, list: &PageList) -> Option<Chunk> {
        match self.direction {
            Direction::LeftUp => self.next_up(list),
            Direction::RightDown => self.next_down(list),
        }
    }

    fn next_down(&mut self, list: &PageList) -> Option<Chunk> {
        let row = self.row?;
        match self.limit {
            PageLimit::None => {
                let rows = list.node_rows(row.node);
                self.row = list.node(row.node).next.map(Pin::new);
                Some(Chunk {
                    node: row.node,
                    start: row.y,
                    end: rows as CellCountInt,
                })
            }

            PageLimit::Count(mut limit) => {
                assert!(limit > 0);
                let available = list.node_rows(row.node) - usize::from(row.y);
                let len = available.min(limit);
                limit -= len;
                self.limit = PageLimit::Count(limit);
                self.row = if limit > 0 {
                    list.pin_down(row, len)
                } else {
                    None
                };
                Some(Chunk {
                    node: row.node,
                    start: row.y,
                    end: row.y + len as CellCountInt,
                })
            }

            PageLimit::Row(limit_row) => {
                if limit_row.node != row.node {
                    self.row = list.node(row.node).next.map(Pin::new);
                    Some(Chunk {
                        node: row.node,
                        start: row.y,
                        end: list.node_rows(row.node) as CellCountInt,
                    })
                } else {
                    self.row = None;
                    if row.y > limit_row.y {
                        return None;
                    }
                    Some(Chunk {
                        node: row.node,
                        start: row.y,
                        end: limit_row.y + 1,
                    })
                }
            }
        }
    }

    fn next_up(&mut self, list: &PageList) -> Option<Chunk> {
        let row = self.row?;
        match self.limit {
            PageLimit::None => {
                self.row = list.node(row.node).prev.map(|id| {
                    let rows = list.node_rows(id);
                    Pin::at(id, 0, (rows - 1) as CellCountInt)
                });
                Some(Chunk {
                    node: row.node,
                    start: 0,
                    end: row.y + 1,
                })
            }

            PageLimit::Count(mut limit) => {
                assert!(limit > 0);
                let available = usize::from(row.y) + 1;
                let len = available.min(limit);
                limit -= len;
                self.limit = PageLimit::Count(limit);
                self.row = if limit > 0 {
                    list.pin_up(row, len)
                } else {
                    None
                };
                Some(Chunk {
                    node: row.node,
                    start: (available - len) as CellCountInt,
                    end: available as CellCountInt,
                })
            }

            PageLimit::Row(limit_row) => {
                if limit_row.node != row.node {
                    self.row = list.node(row.node).prev.map(|id| {
                        let rows = list.node_rows(id);
                        Pin::at(id, 0, (rows - 1) as CellCountInt)
                    });
                    Some(Chunk {
                        node: row.node,
                        start: 0,
                        end: row.y + 1,
                    })
                } else {
                    self.row = None;
                    if row.y < limit_row.y {
                        return None;
                    }
                    Some(Chunk {
                        node: row.node,
                        start: limit_row.y,
                        end: row.y + 1,
                    })
                }
            }
        }
    }
}

/// A row iterator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowIterator {
    page_it: PageIterator,
    chunk: Option<Chunk>,
    offset: CellCountInt,
}

impl RowIterator {
    /// An exhausted iterator.
    pub const EMPTY: Self = Self {
        page_it: PageIterator::EMPTY,
        chunk: None,
        offset: 0,
    };

    /// Return the next row pin.
    pub fn next(&mut self, list: &PageList) -> Option<Pin> {
        let chunk = self.chunk?;
        let row = Pin::at(chunk.node, 0, self.offset);

        match self.page_it.direction {
            Direction::RightDown => {
                self.offset += 1;
                if self.offset >= chunk.end {
                    self.chunk = self.page_it.next(list);
                    if let Some(next) = self.chunk {
                        self.offset = next.start;
                    }
                }
            }

            Direction::LeftUp => {
                if self.offset == 0 {
                    self.chunk = self.page_it.next(list);
                    if let Some(next) = self.chunk {
                        self.offset = next.end - 1;
                    }
                } else if self.offset == chunk.start {
                    self.chunk = None;
                } else {
                    self.offset -= 1;
                }
            }
        }

        Some(row)
    }
}

/// A cell iterator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellIterator {
    row_it: RowIterator,
    cell: Option<Pin>,
}

impl CellIterator {
    /// An exhausted iterator.
    pub const EMPTY: Self = Self {
        row_it: RowIterator::EMPTY,
        cell: None,
    };

    /// Return the next cell pin.
    pub fn next(&mut self, list: &PageList) -> Option<Pin> {
        let cell = self.cell?;

        match self.row_it.page_it.direction {
            Direction::RightDown => {
                if usize::from(cell.x) + 1 < list.node_cols(cell.node) {
                    self.cell = Some(Pin {
                        x: cell.x + 1,
                        ..cell
                    });
                } else {
                    self.cell = self.row_it.next(list);
                }
            }

            Direction::LeftUp => {
                if cell.x > 0 {
                    self.cell = Some(Pin {
                        x: cell.x - 1,
                        ..cell
                    });
                } else {
                    self.cell = self.row_it.next(list).map(|next| Pin {
                        x: (list.node_cols(next.node) - 1) as CellCountInt,
                        ..next
                    });
                }
            }
        }

        Some(cell)
    }
}

/// Iterates the first row of each semantic prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptIterator {
    /// Current pin, or null when exhausted.
    pub current: Option<Pin>,
    /// Inclusive limit pin.
    pub limit: Option<Pin>,
    /// Traversal direction.
    pub direction: Direction,
}

impl PromptIterator {
    /// An exhausted iterator.
    pub const EMPTY: Self = Self {
        current: None,
        limit: None,
        direction: Direction::LeftUp,
    };

    /// Return the next prompt start pin.
    pub fn next(&mut self, list: &PageList) -> Option<Pin> {
        match self.direction {
            Direction::LeftUp => self.next_left_up(list),
            Direction::RightDown => self.next_right_down(list),
        }
    }

    fn next_right_down(&mut self, list: &PageList) -> Option<Pin> {
        let start = self.current?;
        let mut current = Some(start);
        let mut decoded = None;

        while let Some(pin) = current {
            let at_limit = self.limit.map(|l| l.eql(pin)).unwrap_or(false);
            let prompt = list.semantic_prompt_at(pin, &mut decoded);
            match prompt {
                page::SemanticPrompt::None => {
                    if at_limit {
                        break;
                    }
                }

                page::SemanticPrompt::Prompt | page::SemanticPrompt::PromptContinuation => {
                    if at_limit {
                        self.current = None;
                        return Some(pin.left(usize::from(pin.x)));
                    }

                    let mut end_pin = pin;
                    while let Some(next) = list.pin_down(end_pin, 1) {
                        let prompt = list.semantic_prompt_at(next, &mut decoded);
                        match prompt {
                            page::SemanticPrompt::PromptContinuation => {
                                if let Some(limit) = self.limit
                                    && limit.eql(next)
                                {
                                    break;
                                }
                            }
                            page::SemanticPrompt::Prompt | page::SemanticPrompt::None => {
                                self.current = Some(next);
                                return Some(pin.left(usize::from(pin.x)));
                            }
                        }
                        end_pin = next;
                    }

                    self.current = None;
                    return Some(pin.left(usize::from(pin.x)));
                }
            }
            current = list.pin_down(pin, 1);
        }

        self.current = None;
        None
    }

    fn next_left_up(&mut self, list: &PageList) -> Option<Pin> {
        let start = self.current?;
        let mut current = Some(start);
        let mut decoded = None;

        while let Some(pin) = current {
            let at_limit = self.limit.map(|l| l.eql(pin)).unwrap_or(false);
            let prompt = list.semantic_prompt_at(pin, &mut decoded);
            match prompt {
                page::SemanticPrompt::None => {
                    if at_limit {
                        break;
                    }
                }

                page::SemanticPrompt::Prompt => {
                    self.current = if at_limit { None } else { list.pin_up(pin, 1) };
                    return Some(pin.left(usize::from(pin.x)));
                }

                page::SemanticPrompt::PromptContinuation => {
                    if at_limit {
                        self.current = None;
                        return Some(pin.left(usize::from(pin.x)));
                    }

                    let mut end_pin = pin;
                    while let Some(prior) = list.pin_up(end_pin, 1) {
                        if let Some(limit) = self.limit
                            && limit.eql(prior)
                        {
                            break;
                        }
                        let prompt = list.semantic_prompt_at(prior, &mut decoded);
                        match prompt {
                            page::SemanticPrompt::None => {
                                self.current = Some(prior);
                                return Some(end_pin.left(usize::from(end_pin.x)));
                            }
                            page::SemanticPrompt::PromptContinuation => {}
                            page::SemanticPrompt::Prompt => {
                                self.current = list.pin_up(prior, 1);
                                return Some(prior.left(usize::from(prior.x)));
                            }
                        }
                        end_pin = prior;
                    }

                    self.current = None;
                    return Some(pin.left(usize::from(pin.x)));
                }
            }
            current = list.pin_up(pin, 1);
        }

        self.current = None;
        None
    }
}

impl PageList {
    /// Create a page iterator over the region described by two points.
    pub fn page_iterator(
        &self,
        direction: Direction,
        tl_pt: Point,
        bl_pt: Option<Point>,
    ) -> PageIterator {
        let tl_pin = self.pin(tl_pt).expect("invalid top-left point");
        let bl_pin = match bl_pt {
            Some(pt) => self.pin(pt).expect("invalid bottom-left point"),
            None => match self.get_bottom_right(tl_pt.tag()) {
                Some(pin) => pin,
                None => return PageIterator::EMPTY,
            },
        };

        match direction {
            Direction::RightDown => self.pin_page_iterator(tl_pin, direction, Some(bl_pin)),
            Direction::LeftUp => self.pin_page_iterator(bl_pin, direction, Some(tl_pin)),
        }
    }

    /// Create a page iterator starting at a pin.
    pub const fn pin_page_iterator(
        &self,
        pin: Pin,
        direction: Direction,
        limit: Option<Pin>,
    ) -> PageIterator {
        PageIterator {
            row: Some(pin),
            limit: match limit {
                Some(pin) => PageLimit::Row(pin),
                None => PageLimit::None,
            },
            direction,
        }
    }

    /// Create a page iterator limited to a row count.
    pub const fn pin_page_iterator_count(
        &self,
        pin: Pin,
        direction: Direction,
        count: usize,
    ) -> PageIterator {
        PageIterator {
            row: Some(pin),
            limit: if count == 0 {
                PageLimit::None
            } else {
                PageLimit::Count(count)
            },
            direction,
        }
    }

    /// Create a row iterator over the region described by two points.
    pub fn row_iterator(
        &self,
        direction: Direction,
        tl_pt: Point,
        bl_pt: Option<Point>,
    ) -> RowIterator {
        let tl_pin = self.pin(tl_pt).expect("invalid top-left point");
        let bl_pin = match bl_pt {
            Some(pt) => self.pin(pt).expect("invalid bottom-left point"),
            None => match self.get_bottom_right(tl_pt.tag()) {
                Some(pin) => pin,
                None => return RowIterator::EMPTY,
            },
        };

        match direction {
            Direction::RightDown => self.pin_row_iterator(tl_pin, direction, Some(bl_pin)),
            Direction::LeftUp => self.pin_row_iterator(bl_pin, direction, Some(tl_pin)),
        }
    }

    /// Create a row iterator starting at a pin.
    pub fn pin_row_iterator(
        &self,
        pin: Pin,
        direction: Direction,
        limit: Option<Pin>,
    ) -> RowIterator {
        let mut page_it = self.pin_page_iterator(pin, direction, limit);
        let Some(chunk) = page_it.next(self) else {
            return RowIterator {
                page_it,
                chunk: None,
                offset: 0,
            };
        };
        let offset = match direction {
            Direction::RightDown => chunk.start,
            Direction::LeftUp => chunk.end - 1,
        };
        RowIterator {
            page_it,
            chunk: Some(chunk),
            offset,
        }
    }

    /// Create a cell iterator over the region described by two points.
    pub fn cell_iterator(
        &self,
        direction: Direction,
        tl_pt: Point,
        bl_pt: Option<Point>,
    ) -> CellIterator {
        let tl_pin = self.pin(tl_pt).expect("invalid top-left point");
        let bl_pin = match bl_pt {
            Some(pt) => self.pin(pt).expect("invalid bottom-left point"),
            None => match self.get_bottom_right(tl_pt.tag()) {
                Some(pin) => pin,
                None => return CellIterator::EMPTY,
            },
        };

        match direction {
            Direction::RightDown => self.pin_cell_iterator(tl_pin, direction, Some(bl_pin)),
            Direction::LeftUp => self.pin_cell_iterator(bl_pin, direction, Some(tl_pin)),
        }
    }

    /// Create a cell iterator starting at a pin.
    pub fn pin_cell_iterator(
        &self,
        pin: Pin,
        direction: Direction,
        limit: Option<Pin>,
    ) -> CellIterator {
        let mut row_it = self.pin_row_iterator(pin, direction, limit);
        let Some(mut cell) = row_it.next(self) else {
            return CellIterator { row_it, cell: None };
        };
        cell.x = pin.x;
        CellIterator {
            row_it,
            cell: Some(cell),
        }
    }

    /// Create a prompt iterator over the region described by two points.
    pub fn prompt_iterator(
        &self,
        direction: Direction,
        tl_pt: Point,
        bl_pt: Option<Point>,
    ) -> PromptIterator {
        let tl_pin = self.pin(tl_pt).expect("invalid top-left point");
        let bl_pin = match bl_pt {
            Some(pt) => self.pin(pt).expect("invalid bottom-left point"),
            None => match self.get_bottom_right(tl_pt.tag()) {
                Some(pin) => pin,
                None => return PromptIterator::EMPTY,
            },
        };

        match direction {
            Direction::RightDown => self.pin_prompt_iterator(tl_pin, direction, Some(bl_pin)),
            Direction::LeftUp => self.pin_prompt_iterator(bl_pin, direction, Some(tl_pin)),
        }
    }

    /// Create a prompt iterator starting at a pin.
    pub const fn pin_prompt_iterator(
        &self,
        pin: Pin,
        direction: Direction,
        limit: Option<Pin>,
    ) -> PromptIterator {
        PromptIterator {
            current: Some(pin),
            limit,
            direction,
        }
    }

    /// Read a row from a pin without restoring a compressed page.
    ///
    /// # Safety
    ///
    /// The pin must point at a live coordinate on a resident page. The
    /// returned row pointer is invalidated by page mutation.
    pub unsafe fn pin_row_and_cell_ro(&self, pin: Pin) -> page::RowAndCell {
        let node = self.node(pin.node);
        assert!(!node.is_compressed());
        let page = node.metadata().page;
        page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y))
    }

    fn semantic_prompt_at(
        &self,
        pin: Pin,
        decoded: &mut Option<(NodeId, PreservedPage)>,
    ) -> page::SemanticPrompt {
        let node = self.node(pin.node);
        let page: &Page = if node.is_compressed() {
            if decoded.as_ref().is_none_or(|(id, _)| *id != pin.node) {
                *decoded = self
                    .page_preserving_state(pin.node)
                    .ok()
                    .map(|page| (pin.node, page));
            }
            let Some((_, PreservedPage::Owned(page))) = decoded else {
                return page::SemanticPrompt::None;
            };
            page
        } else {
            node.metadata().page
        };
        // SAFETY: the resident or decoded page owns the pinned row.
        unsafe { (*page.get_row(usize::from(pin.y))).semantic_prompt() }
    }
}

impl PageList {
    /// Grow the active area by exactly one row.
    ///
    /// Returns the newly allocated node if one was created or reused.
    pub fn grow(&mut self) -> Result<Option<NodeId>, PageError> {
        self.page_compression.mark_activity();

        let last = self.last.expect("empty page list");
        let cap_rows = usize::from(self.node_capacity(last).rows);
        let node_rows = self.node_rows(last);

        if cap_rows > node_rows {
            let page = self.page(last);
            page.size.rows += 1;
            self.total_rows += 1;
            let limits = self.limits;
            limits.enforce(self, LimitKey::Lines, DestroyMode::Retain);
            self.assert_integrity();
            return Ok(None);
        }

        let grow_cap = self.grow_capacity(last);
        let cap = grow_cap.cap;
        let layout = Page::layout(cap);
        let pooled = layout.total_size <= std_size();
        let new_size = if pooled {
            std_size()
        } else {
            layout.total_size
        };

        // Prune the first page if allocating would exceed the byte limit.
        if self.first.is_some()
            && self.first != self.last
            && self.page_size + new_size > self.limits.max(LimitKey::Bytes)
        {
            let first = self.first.expect("empty list");
            let first_rows = self.node_rows(first);

            // Tentatively remove the page.
            self.unlink(first);
            self.total_rows -= first_rows;

            let can_prune = self.total_rows + 1 >= usize::from(self.rows);
            if !can_prune {
                self.link_prepend(first);
                self.total_rows += first_rows;
            } else {
                if self.viewport == Viewport::Pin
                    && let Some(offset) = self.viewport_pin_row_offset.as_mut()
                {
                    if *offset < first_rows {
                        self.viewport = Viewport::Top;
                    } else {
                        *offset -= first_rows;
                    }
                }

                let first_new = self.first.expect("page list became empty");
                for id in self.tracked_pins.clone() {
                    let pin = self.pin_mut(id);
                    if pin.node == first {
                        pin.node = first_new;
                        pin.y = 0;
                        pin.x = 0;
                        pin.garbage = true;
                    }
                }
                self.pin_mut(self.viewport_pin).garbage = false;

                let owned = self.node(first).owned;
                if owned == Owned::Pool
                    && pooled
                    && self.node_mut(first).prepare_backing_for_reuse()
                {
                    // Reuse the removed item for the new last page.
                    let mut node = self.pool.take_node(first).expect("invalid node");
                    self.page_size = self.page_size.saturating_sub(std_size());
                    let was_compressed = node.is_compressed();
                    let mut page = node.take_page();
                    let len = Page::layout(page.capacity).total_size;
                    // SAFETY: the pool item owns at least `len` bytes.
                    unsafe {
                        if !PageAlloc::RESTORES_ZEROED || !was_compressed {
                            std::ptr::write_bytes(page.memory, 0, len);
                        }
                        page = Page::init_buf(size::OffsetBuf::init(page.memory), layout);
                    }
                    page.size.rows = 1;
                    node.replace_data(Data::Resident(page));
                    node.owned = Owned::Pool;
                    node.serial = self.page_serial;
                    self.page_serial += 1;
                    node.prev = None;
                    node.next = None;
                    self.pool.put_node(first, node);

                    let last = self.last.expect("empty page list");
                    self.link_insert_after(last, first);
                    self.page_size += std_size();
                    self.total_rows += 1;
                    self.push_grow_hint(grow_cap.need, grow_cap.used);
                    let limits = self.limits;
                    limits.enforce(self, LimitKey::Bytes, DestroyMode::Reclaim);
                    limits.enforce(self, LimitKey::Lines, DestroyMode::Reclaim);
                    self.assert_integrity();
                    return Ok(Some(first));
                }

                self.destroy_node(first);
            }
        }

        let (id, item_size) = create_page_ext(&mut self.pool, cap, false, &mut self.page_serial)?;
        {
            let page = self.page(id);
            page.size.rows = 1;
        }
        self.link_append(id);
        self.page_size += item_size;
        self.push_grow_hint(grow_cap.need, grow_cap.used);
        self.total_rows += 1;

        let limits = self.limits;
        limits.enforce(self, LimitKey::Bytes, DestroyMode::Reclaim);
        limits.enforce(self, LimitKey::Lines, DestroyMode::Retain);
        self.assert_integrity();
        Ok(Some(id))
    }

    /// Grow by `n` rows.
    pub fn grow_rows(&mut self, n: usize) -> Result<(), PageError> {
        for _ in 0..n {
            self.grow()?;
        }
        Ok(())
    }

    const fn push_grow_hint(&mut self, need: Capacity, used: GrowHintUsed) {
        self.grow_hints[self.grow_hint_next] = Some(GrowHint { need, used });
        self.grow_hint_next = (self.grow_hint_next + 1) % GROW_HINT_PAGES;
    }

    fn grow_hint(&self) -> Option<Capacity> {
        let mut result: Option<Capacity> = None;
        for hint in self.grow_hints.iter().flatten() {
            match result.as_mut() {
                None => result = Some(hint.need),
                Some(acc) => {
                    acc.styles = acc.styles.max(hint.need.styles);
                    acc.grapheme_bytes = acc.grapheme_bytes.max(hint.need.grapheme_bytes);
                    acc.string_bytes = acc.string_bytes.max(hint.need.string_bytes);
                    acc.hyperlink_bytes = acc.hyperlink_bytes.max(hint.need.hyperlink_bytes);
                    acc.hyperlink_cells = acc.hyperlink_cells.max(hint.need.hyperlink_cells);
                }
            }
        }
        result
    }

    fn grow_capacity(&mut self, last: NodeId) -> GrowCapacity {
        let need = self.utilization_capacity(last);

        let used = match self.page_if_resident(last) {
            Some(page) => GrowHintUsed::from_usage(page.usage()),
            None => GrowHintUsed::ALL,
        };

        let mut cap = need;
        if let Some(all) = self.grow_hint() {
            let newest = self.grow_hints
                [(self.grow_hint_next + GROW_HINT_PAGES - 1) % GROW_HINT_PAGES]
                .expect("grow hint ring inconsistency");

            macro_rules! dimension {
                ($field:ident, $used:ident) => {
                    let hint = if used.$used || newest.used.$used {
                        all.$field
                    } else {
                        newest.need.$field
                    };
                    cap.$field = cap.$field.max(hint);
                };
            }
            dimension!(styles, styles);
            dimension!(grapheme_bytes, grapheme_bytes);
            dimension!(string_bytes, string_bytes);
            dimension!(hyperlink_bytes, hyperlink_bytes);
            dimension!(hyperlink_cells, hyperlink_cells);
        }

        let heap_size = Page::layout(cap).total_size;
        if heap_size > std_size()
            && let Some(fitted) = cap.fit_rows(std_size())
        {
            let rows = u64::from(fitted.rows);
            if !(rows * heap_size as u64 * 10 < u64::from(cap.rows) * std_size() as u64 * 9) {
                return GrowCapacity {
                    cap: fitted,
                    need,
                    used,
                };
            }
        }

        if heap_size > size::MAX_PAGE_SIZE as usize {
            return GrowCapacity {
                cap: initial_capacity(self.cols),
                need,
                used,
            };
        }

        GrowCapacity { cap, need, used }
    }

    fn utilization_capacity(&mut self, node: NodeId) -> Capacity {
        let mut cap = initial_capacity(self.cols);
        let Some(page) = self.page_if_resident(node) else {
            return cap;
        };
        let prev = page.capacity;
        let usage = scale_usage(
            page.usage(),
            usize::from(page.size.rows),
            usize::from(cap.rows),
        );

        cap.styles = dimension_next_capacity(
            usize::from(prev.styles),
            usize::from(cap.styles),
            usage.styles,
            style::Set::capacity_for_count(headroom(usage.styles.used)),
            usize::from(u16::MAX),
        ) as u16;

        cap.grapheme_bytes = dimension_next_capacity(
            prev.grapheme_bytes as usize,
            cap.grapheme_bytes as usize,
            usage.grapheme_bytes,
            headroom(usage.grapheme_bytes.used),
            u32::MAX as usize,
        ) as u32;

        cap.string_bytes = dimension_next_capacity(
            prev.string_bytes as usize,
            cap.string_bytes as usize,
            usage.string_bytes,
            headroom(usage.string_bytes.used),
            u32::MAX as usize,
        ) as u32;

        cap.hyperlink_bytes = dimension_next_capacity(
            usize::from(prev.hyperlink_bytes),
            usize::from(cap.hyperlink_bytes),
            usage.hyperlink_set,
            if usage.hyperlink_set.used == 0 {
                0
            } else {
                Page::hyperlink_bytes_for_count(
                    headroom(usage.hyperlink_set.used).max(HYPERLINK_SET_CARRY_MIN),
                )
            },
            usize::from(u16::MAX),
        ) as u16;

        cap.hyperlink_cells = dimension_next_capacity(
            usize::from(prev.hyperlink_cells),
            usize::from(cap.hyperlink_cells),
            usage.hyperlink_map,
            headroom(usage.hyperlink_map.used),
            usize::from(u16::MAX),
        ) as u16;

        cap
    }

    /// Fill a pooled capacity with as many rows as fit at no extra cost.
    pub fn fill_pooled(cap: Capacity) -> Capacity {
        if Page::layout(cap).total_size > std_size() {
            return cap;
        }
        cap.fit_rows(std_size()).unwrap_or(cap)
    }

    /// Increase a page's capacity in the given dimension.
    pub fn increase_capacity(
        &mut self,
        node: NodeId,
        adjustment: Option<IncreaseCapacity>,
    ) -> Result<NodeId, IncreaseCapacityError> {
        let page_cap = self.node_capacity(node);

        let mut cap = page_cap;
        if let Some(adjustment) = adjustment {
            let old = match adjustment {
                IncreaseCapacity::Styles => page_cap.styles,
                IncreaseCapacity::GraphemeBytes => page_cap.grapheme_bytes as u16,
                IncreaseCapacity::HyperlinkBytes => page_cap.hyperlink_bytes,
                IncreaseCapacity::HyperlinkCells => page_cap.hyperlink_cells,
                IncreaseCapacity::StringBytes => 0,
            };
            let _ = old;

            match adjustment {
                IncreaseCapacity::Styles => {
                    let old = page_cap.styles;
                    let new = grow_dimension_u16(old, STD_CAPACITY.styles)?;
                    cap.styles = new;
                }
                IncreaseCapacity::GraphemeBytes => {
                    let old = page_cap.grapheme_bytes;
                    let new = grow_dimension_u32(old, STD_CAPACITY.grapheme_bytes)?;
                    cap.grapheme_bytes = new;
                }
                IncreaseCapacity::StringBytes => {
                    let old = page_cap.string_bytes;
                    let new = grow_dimension_u32(old, STD_CAPACITY.string_bytes)?;
                    cap.string_bytes = new;
                }
                IncreaseCapacity::HyperlinkBytes => {
                    let old = page_cap.hyperlink_bytes;
                    let new = grow_dimension_u16(old, STD_CAPACITY.hyperlink_bytes)?;
                    cap.hyperlink_bytes = new;
                }
                IncreaseCapacity::HyperlinkCells => {
                    let old = page_cap.hyperlink_cells;
                    let new = grow_dimension_u16(old, STD_CAPACITY.hyperlink_cells)?;
                    cap.hyperlink_cells = new;
                }
            }

            if Page::layout(cap).total_size > size::MAX_PAGE_SIZE as usize {
                return Err(IncreaseCapacityError::OutOfSpace);
            }

            cap = self.project_capacity(node, adjustment, page_cap, cap);
        }

        let new_node = self.create_page_node(cap)?;
        let old_rows = self.node_rows(node);
        let old_cols = self.node_cols(node);

        let (src, new_page) = self.pages_mut(node, new_node);
        new_page.size.rows = old_rows as CellCountInt;
        new_page.size.cols = old_cols as CellCountInt;
        new_page
            .clone_from(src, 0, old_rows)
            .expect("capacity increase clone failed");
        new_page.dirty = src.dirty;

        for id in self.tracked_pins.clone() {
            let pin = self.pin_mut(id);
            if pin.node == node {
                pin.node = new_node;
            }
        }

        self.link_insert_before(node, new_node);
        self.unlink(node);
        self.destroy_node(node);
        self.page_compression.mark_activity();
        self.assert_integrity();
        Ok(new_node)
    }

    fn project_capacity(
        &mut self,
        node: NodeId,
        adjustment: IncreaseCapacity,
        old_cap: Capacity,
        cap: Capacity,
    ) -> Capacity {
        let Some(page) = self.page_if_resident(node) else {
            return cap;
        };
        let usage = page.usage();
        let page_rows = usize::from(page.size.rows);
        if page_rows == 0 {
            return cap;
        }

        let projected = match adjustment {
            IncreaseCapacity::Styles => {
                let used = usage.styles.used as u64;
                let density = used * u64::from(cap.rows) / page_rows as u64;
                let projected = density + density / 4;
                let floor = u64::from(STD_CAPACITY.styles);
                let max = u64::from(u16::MAX);
                let projected = projected
                    .min(u64::from(old_cap.styles).max(floor) * 32)
                    .min(max);
                if projected <= u64::from(cap.styles) {
                    return cap;
                }
                let mut result = cap;
                result.styles = projected as u16;
                result
            }
            IncreaseCapacity::GraphemeBytes => {
                let used = usage.grapheme_bytes.used as u64;
                let density = used * u64::from(cap.rows) / page_rows as u64;
                let projected = density + density / 4;
                let floor = u64::from(STD_CAPACITY.grapheme_bytes);
                let projected = projected
                    .min(u64::from(old_cap.grapheme_bytes).max(floor) * 32)
                    .min(u32::MAX as u64);
                if projected <= u64::from(cap.grapheme_bytes) {
                    return cap;
                }
                let mut result = cap;
                result.grapheme_bytes = projected as u32;
                result
            }
            IncreaseCapacity::StringBytes => {
                let used = usage.string_bytes.used as u64;
                let density = used * u64::from(cap.rows) / page_rows as u64;
                let projected = density + density / 4;
                let floor = u64::from(cap.rows) * 64;
                let projected = projected
                    .min(u64::from(old_cap.string_bytes).max(floor) * 32)
                    .min(u32::MAX as u64);
                if projected <= u64::from(cap.string_bytes) {
                    return cap;
                }
                let mut result = cap;
                result.string_bytes = projected as u32;
                result
            }
            IncreaseCapacity::HyperlinkBytes => {
                let used = Page::hyperlink_bytes_for_count(usage.hyperlink_set.used) as u64;
                let density = used * u64::from(cap.rows) / page_rows as u64;
                let projected = density + density / 4;
                let floor = Page::hyperlink_bytes_for_count(usize::from(cap.rows)) as u64;
                let projected = projected
                    .min(u64::from(old_cap.hyperlink_bytes).max(floor) * 32)
                    .min(u64::from(u16::MAX));
                if projected <= u64::from(cap.hyperlink_bytes) {
                    return cap;
                }
                let mut result = cap;
                result.hyperlink_bytes = projected as u16;
                result
            }
            IncreaseCapacity::HyperlinkCells => {
                let used = usage.hyperlink_map.used as u64;
                let density = used * u64::from(cap.rows) / page_rows as u64;
                let projected = density + density / 4;
                let floor = u64::from(cap.rows);
                let projected = projected
                    .min(u64::from(old_cap.hyperlink_cells).max(floor) * 32)
                    .min(u64::from(u16::MAX));
                if projected <= u64::from(cap.hyperlink_cells) {
                    return cap;
                }
                let mut result = cap;
                result.hyperlink_cells = projected as u16;
                result
            }
        };
        if Page::layout(projected).total_size > size::MAX_PAGE_SIZE as usize {
            cap
        } else {
            projected
        }
    }

    fn create_page_node(&mut self, cap: Capacity) -> Result<NodeId, PageError> {
        let (id, item_size) = create_page_ext(&mut self.pool, cap, false, &mut self.page_serial)?;
        self.page_size += item_size;
        Ok(id)
    }
}

/// Which capacity dimension to increase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncreaseCapacity {
    /// Style set capacity.
    Styles,
    /// Grapheme allocator bytes.
    GraphemeBytes,
    /// Hyperlink set bytes.
    HyperlinkBytes,
    /// Hyperlink map cells.
    HyperlinkCells,
    /// String allocator bytes.
    StringBytes,
}

impl IncreaseCapacity {
    /// The dimension needed for a row-clone error, or null for a rehash.
    pub const fn for_clone_error(err: page::CloneFromError) -> Option<Self> {
        match err {
            page::CloneFromError::StyleSetNeedsRehash
            | page::CloneFromError::HyperlinkSetNeedsRehash => None,
            page::CloneFromError::StyleSetOutOfMemory => Some(Self::Styles),
            page::CloneFromError::StringAllocOutOfMemory => Some(Self::StringBytes),
            page::CloneFromError::HyperlinkSetOutOfMemory => Some(Self::HyperlinkBytes),
            page::CloneFromError::HyperlinkMapOutOfMemory => Some(Self::HyperlinkCells),
            page::CloneFromError::GraphemeMapOutOfMemory
            | page::CloneFromError::GraphemeAllocOutOfMemory => Some(Self::GraphemeBytes),
        }
    }
}

/// Failure to increase capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncreaseCapacityError {
    /// System allocation failure.
    OutOfMemory,
    /// The page is already at its maximum capacity.
    OutOfSpace,
}

impl From<PageError> for IncreaseCapacityError {
    fn from(value: PageError) -> Self {
        match value {
            PageError::OutOfMemory => Self::OutOfMemory,
            PageError::OutOfSize | PageError::OutOfSpace => Self::OutOfSpace,
        }
    }
}

const HYPERLINK_SET_CARRY_MIN: usize = 32;

const fn headroom(used: usize) -> usize {
    used + used / 2
}

fn dimension_next_capacity(
    prev: usize,
    standard: usize,
    usage: page::Amount,
    request: usize,
    max: usize,
) -> usize {
    if usage.used.saturating_mul(3) < usage.capacity {
        return request.max(standard).min(max);
    }
    prev.max(standard).min(max)
}

fn grow_dimension_u16(old: u16, default: u16) -> Result<u16, IncreaseCapacityError> {
    if old == 0 {
        return Ok(default);
    }
    old.checked_mul(2)
        .ok_or(IncreaseCapacityError::OutOfSpace)
        .or({
            if old < u16::MAX {
                Ok(u16::MAX)
            } else {
                Err(IncreaseCapacityError::OutOfSpace)
            }
        })
}

fn grow_dimension_u32(old: u32, default: u32) -> Result<u32, IncreaseCapacityError> {
    if old == 0 {
        return Ok(default);
    }
    old.checked_mul(2)
        .ok_or(IncreaseCapacityError::OutOfSpace)
        .or({
            if old < u32::MAX {
                Ok(u32::MAX)
            } else {
                Err(IncreaseCapacityError::OutOfSpace)
            }
        })
}

fn scale_usage(usage: page::Usage, from_rows: usize, to_rows: usize) -> page::Usage {
    if from_rows == 0 {
        return usage;
    }
    let mut result = usage;
    for amount in [
        &mut result.styles,
        &mut result.grapheme_bytes,
        &mut result.string_bytes,
        &mut result.hyperlink_set,
        &mut result.hyperlink_map,
    ] {
        let scaled = amount.used as u64 * to_rows as u64 / from_rows as u64;
        amount.used = (scaled as usize).min(amount.capacity);
    }
    result
}

struct GrowCapacity {
    cap: Capacity,
    need: Capacity,
    used: GrowHintUsed,
}

// Re-export style default id for tests and callers.
pub use style::DEFAULT_ID as DEFAULT_STYLE_ID;

impl PageList {
    /// Clear the screen by scrolling written contents into scrollback.
    pub fn scroll_clear(&mut self) -> Result<(), PageError> {
        let non_empty: usize = 'outer: {
            let mut current = self.last.expect("empty page list");
            let mut n = 0usize;
            let cols = usize::from(self.cols);
            loop {
                let rows = self.node_rows(current);
                for i in 0..rows {
                    let rev_i = rows - i - 1;
                    let page = self.page(current);
                    let row = unsafe { &*page.get_row(rev_i) };
                    if !row.blank() {
                        let cells = unsafe { page.get_cells(row) };
                        if !PageCell::is_empty_all(&cells[..cols]) {
                            break 'outer usize::from(self.rows) - n;
                        }
                    }
                    n += 1;
                    if n > usize::from(self.rows) {
                        break 'outer 0;
                    }
                }
                match self.node(current).prev {
                    Some(prev) => current = prev,
                    None => break 'outer 0,
                }
            }
        };

        for _ in 0..non_empty {
            self.grow()?;
        }
        self.assert_integrity();
        Ok(())
    }

    /// Erase exactly one row, shifting following rows up.
    ///
    /// This does not change the size of any page.
    pub fn erase_row(&mut self, pt: Point) -> Result<(), PageError> {
        let pn = self.pin(pt).ok_or(PageError::OutOfSpace)?;
        let mut node = pn.node;
        self.page_compression.mark_activity();

        self.invalidate_node_layout(node);
        {
            let len = self.node_rows(node);
            let page = self.page(node);
            // SAFETY: rows are contiguous and `len` rows exist.
            let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(0), len) };
            rows[usize::from(pn.y)..].rotate_left(1);
            page.dirty = true;
        }

        for id in self.tracked_pins.clone() {
            let pin = self.pin_mut(id);
            if pin.node == node && pin.y > pn.y {
                pin.y -= 1;
            }
        }
        // Only pins below the erased row move, possibly across pages.
        self.viewport_pin_row_offset = None;

        while let Some(next) = self.node(node).next {
            let next_rows = self.node_rows(next);
            let dst_y = self.node_rows(node) - 1;
            let _ = self.clone_row_grow_capacity(node, dst_y, next, 0);

            self.invalidate_node_layout(next);
            let page = self.page(next);
            // SAFETY: rows are contiguous.
            let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(0), next_rows) };
            rows.rotate_left(1);
            page.dirty = true;

            let prev = self.node(next).prev.expect("next has no previous");
            let prev_rows = self.node_rows(prev);
            for id in self.tracked_pins.clone() {
                let pin = self.pin_mut(id);
                if pin.node != next {
                    continue;
                }
                if pin.y == 0 {
                    pin.node = prev;
                    pin.y = (prev_rows - 1) as CellCountInt;
                } else {
                    pin.y -= 1;
                }
            }
            node = next;
        }

        let rows = self.node_rows(node);
        let page = self.page(node);
        unsafe { page.reset_row(page.get_row(rows - 1)) };
        self.fixup_viewport(0);
        self.assert_integrity();
        Ok(())
    }

    /// Erase a row and shift at most `limit` following rows up.
    pub fn erase_row_bounded(&mut self, pt: Point, limit: usize) -> Result<(), PageError> {
        let pn = self.pin(pt).ok_or(PageError::OutOfSpace)?;
        let mut node = pn.node;
        self.page_compression.mark_activity();

        let y = usize::from(pn.y);
        let node_rows = self.node_rows(node);
        if node_rows - y > limit {
            self.invalidate_node_layout(node);
            {
                let page = self.page(node);
                unsafe { page.reset_row(page.get_row(y)) };
                let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(y), limit + 1) };
                rows.rotate_left(1);
                page.dirty = true;
            }

            if self.viewport == Viewport::Pin {
                let vp = self.pin_get(self.viewport_pin);
                if let Some(offset) = self.viewport_pin_row_offset.as_mut()
                    && vp.node == node
                    && vp.y >= pn.y
                    && vp.y <= pn.y + limit as CellCountInt
                    && vp.y != 0
                {
                    *offset -= 1;
                }
            }

            for id in self.tracked_pins.clone() {
                let pin = self.pin_mut(id);
                if pin.node == node && pin.y >= pn.y && pin.y <= pn.y + limit as CellCountInt {
                    if pin.y == 0 {
                        pin.x = 0;
                    } else {
                        pin.y -= 1;
                    }
                }
            }
            return Ok(());
        }

        self.invalidate_node_layout(node);
        {
            let page = self.page(node);
            // SAFETY: rows contiguous.
            let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(0), node_rows) };
            rows[y..].rotate_left(1);
            page.dirty = true;
        }

        let mut shifted = node_rows - y;

        if self.viewport == Viewport::Pin {
            let vp = self.pin_get(self.viewport_pin);
            if let Some(offset) = self.viewport_pin_row_offset.as_mut()
                && vp.node == node
                && vp.y >= pn.y
                && vp.y != 0
            {
                *offset -= 1;
            }
        }

        for id in self.tracked_pins.clone() {
            let pin = self.pin_mut(id);
            if pin.node == node && pin.y >= pn.y {
                if pin.y == 0 {
                    pin.x = 0;
                } else {
                    pin.y -= 1;
                }
            }
        }

        while let Some(next) = self.node(node).next {
            let next_rows = self.node_rows(next);
            let dst_y = self.node_rows(node) - 1;
            let _ = self.clone_row_grow_capacity(node, dst_y, next, 0);

            let shifted_limit = limit - shifted;
            if next_rows > shifted_limit {
                self.invalidate_node_layout(next);
                {
                    let page = self.page(next);
                    unsafe { page.reset_row(page.get_row(0)) };
                    let rows = unsafe {
                        std::slice::from_raw_parts_mut(page.get_row(0), shifted_limit + 1)
                    };
                    rows.rotate_left(1);
                    page.dirty = true;
                }

                if self.viewport == Viewport::Pin {
                    let vp = self.pin_get(self.viewport_pin);
                    if let Some(offset) = self.viewport_pin_row_offset.as_mut()
                        && vp.node == next
                        && vp.y <= shifted_limit as CellCountInt
                    {
                        *offset -= 1;
                    }
                }

                let prev = self.node(next).prev.expect("next has no previous");
                let prev_rows = self.node_rows(prev);
                for id in self.tracked_pins.clone() {
                    let pin = self.pin_mut(id);
                    if pin.node != next || pin.y > shifted_limit as CellCountInt {
                        continue;
                    }
                    if pin.y == 0 {
                        pin.node = prev;
                        pin.y = (prev_rows - 1) as CellCountInt;
                    } else {
                        pin.y -= 1;
                    }
                }
                return Ok(());
            }

            self.invalidate_node_layout(next);
            {
                let page = self.page(next);
                let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(0), next_rows) };
                rows.rotate_left(1);
                page.dirty = true;
            }
            shifted += next_rows;

            if self.viewport == Viewport::Pin {
                let vp = self.pin_get(self.viewport_pin);
                if let Some(offset) = self.viewport_pin_row_offset.as_mut()
                    && vp.node == next
                {
                    *offset -= 1;
                }
            }

            let prev = self.node(next).prev.expect("next has no previous");
            let prev_rows = self.node_rows(prev);
            for id in self.tracked_pins.clone() {
                let pin = self.pin_mut(id);
                if pin.node != next {
                    continue;
                }
                if pin.y == 0 {
                    pin.node = prev;
                    pin.y = (prev_rows - 1) as CellCountInt;
                } else {
                    pin.y -= 1;
                }
            }
            node = next;
        }

        let rows = self.node_rows(node);
        let page = self.page(node);
        unsafe { page.reset_row(page.get_row(rows - 1)) };
        self.assert_integrity();
        Ok(())
    }

    /// Clone a source row into `dst_y`, increasing capacity as needed.
    fn clone_row_grow_capacity(
        &mut self,
        mut node: NodeId,
        dst_y: usize,
        src_node: NodeId,
        src_row: usize,
    ) -> NodeId {
        assert!(src_node != node);

        loop {
            let copy_result = {
                let (src_page, page) = self.pages_mut(src_node, node);
                page.clone_row_from(src_page, dst_y, src_row)
            };

            match copy_result {
                Ok(()) => return node,
                Err(err) => {
                    let adjustment = IncreaseCapacity::for_clone_error(err);
                    node = self
                        .increase_capacity(node, adjustment)
                        .expect("increaseCapacity failed while cloning row");
                }
            }
        }
    }

    /// Erase all history rows, optionally up to a bottom-left bound.
    pub fn erase_history(&mut self, bl_pt: Option<Point>) {
        self.erase_rows(
            Point::History(Coordinate::default()),
            bl_pt,
            DestroyMode::Reclaim,
        );
    }

    /// Clear all scrollback and release idle backing left by earlier operations.
    pub(super) fn clear_history(&mut self) {
        self.erase_rows(
            Point::History(Coordinate::default()),
            None,
            DestroyMode::Release,
        );
        self.pool.reset(ResetMode::FreeAll);
    }

    /// Erase active rows from the top through `y` inclusive.
    pub fn erase_active(&mut self, y: CellCountInt) {
        assert!(y < self.rows);
        self.erase_rows(
            Point::Active(Coordinate::default()),
            Some(Point::Active(Coordinate {
                x: 0,
                y: u32::from(y),
            })),
            DestroyMode::Reclaim,
        );
    }

    fn erase_rows(&mut self, tl_pt: Point, bl_pt: Option<Point>, mode: DestroyMode) {
        self.page_compression.mark_activity();
        let mut erased = 0usize;
        let discard = tl_pt.tag() == Tag::History;

        let mut it = self.page_iterator(Direction::RightDown, tl_pt, bl_pt);
        while let Some(chunk) = it.next(self) {
            if chunk.full_page(self) {
                let is_only =
                    self.node(chunk.node).next.is_none() && self.node(chunk.node).prev.is_none();
                if is_only {
                    self.invalidate_node_layout(chunk.node);
                    let page = self.page(chunk.node);
                    erased += usize::from(page.size.rows);
                    let cols = page.size.cols;
                    page.reinit();
                    page.size.cols = cols;
                    page.size.rows = 0;
                    break;
                }

                erased += self.node_rows(chunk.node);
                if discard {
                    for id in self.tracked_pins.clone() {
                        let pin = self.pin_mut(id);
                        if pin.node == chunk.node {
                            pin.garbage = true;
                        }
                    }
                }
                self.erase_page(chunk.node, mode);
                continue;
            }

            self.invalidate_node_layout(chunk.node);
            let node_rows = self.node_rows(chunk.node);
            // The first active row can share a page with history.
            let count = chunk.end - chunk.start;
            let remaining = node_rows - usize::from(count);
            let page = self.page(chunk.node);

            // SAFETY: rows are contiguous.
            let rows = unsafe { std::slice::from_raw_parts_mut(page.get_row(0), node_rows) };
            let start = usize::from(chunk.start);
            rows[start..].rotate_left(usize::from(count));
            for row in &mut rows[start..remaining] {
                row.set_dirty(true);
            }
            for row in &mut rows[remaining..] {
                let ptr = row as *mut Row;
                unsafe { page.reset_row(ptr) };
            }
            page.size.rows = remaining as CellCountInt;

            for id in self.tracked_pins.clone() {
                let pin = self.pin_mut(id);
                if pin.node != chunk.node || pin.y < chunk.start {
                    continue;
                }
                if pin.y >= chunk.end {
                    pin.y -= count;
                } else {
                    pin.y = chunk.start.min((remaining - 1) as CellCountInt);
                    pin.x = 0;
                    if discard {
                        pin.garbage = true;
                    }
                }
            }
            erased += usize::from(count);
        }

        self.total_rows = self.total_rows.saturating_sub(erased);

        if tl_pt.tag() == Tag::Active {
            for _ in 0..erased {
                if self.grow().is_err() {
                    return;
                }
            }
        }

        self.fixup_viewport(if discard { erased } else { 0 });
        self.assert_integrity();
    }

    /// Return the number of trailing blank lines, up to `max`.
    pub fn trailing_blank_lines(&mut self, max: usize) -> usize {
        let mut count = 0usize;
        let mut current = self.last;
        while let Some(id) = current {
            let len = self.node_rows(id);
            let cols = self.node_cols(id);
            for i in 0..len {
                let rev_i = len - i - 1;
                let page = self.page(id);
                let row = unsafe { &*page.get_row(rev_i) };
                // SAFETY: the row belongs to this page.
                let cells = unsafe { page.get_cells(row) };
                if PageCell::has_text_any(&cells[..cols]) {
                    return count;
                }
                count += 1;
                if count >= max {
                    return count;
                }
            }
            current = self.node(id).prev;
        }
        count
    }

    /// Trim up to `max` trailing blank rows. Does not update `total_rows`.
    fn trim_trailing_blank_rows(&mut self, max: usize) -> usize {
        let mut trimmed = 0usize;
        let mut invalidated: Option<NodeId> = None;
        let Some(bl_pin) = self.get_bottom_right(Tag::Screen) else {
            return 0;
        };
        let mut it = self.pin_row_iterator(bl_pin, Direction::LeftUp, None);
        while let Some(row_pin) = it.next(self) {
            let rac = self.pin_row_and_cell(row_pin);
            let row = unsafe { &*rac.row };
            if !row.blank() && PageCell::has_text_any(self.pin_cells(row_pin, CellSubset::All)) {
                return trimmed;
            }

            for id in self.tracked_pins.clone() {
                let pin = self.pin_get(id);
                if pin.node == row_pin.node && pin.y == row_pin.y {
                    return trimmed;
                }
            }

            if self.node_rows(row_pin.node) > 1 && invalidated != Some(row_pin.node) {
                self.invalidate_node_layout(row_pin.node);
                invalidated = Some(row_pin.node);
            }

            {
                let page = self.page(row_pin.node);
                unsafe { page.reset_row(page.get_row(usize::from(row_pin.y))) };
                page.size.rows -= 1;
            }

            if self.node_rows(row_pin.node) == 0 {
                self.erase_page(row_pin.node, DestroyMode::Reclaim);
            }

            trimmed += 1;
            if trimmed >= max {
                return trimmed;
            }
        }
        trimmed
    }
}

// Coordinates are re-exported to keep call sites close to Ghostty's API.
pub use point::Coordinate as PointCoordinate;
pub use point::Point as TerminalPoint;
pub use point::Tag as PointTag;

/// Resize options.
#[derive(Debug, Clone, Copy)]
pub struct Resize {
    /// New column count.
    pub cols: Option<CellCountInt>,
    /// New row count.
    pub rows: Option<CellCountInt>,
    /// Whether to reflow text.
    pub reflow: bool,
    /// Current cursor position.
    pub cursor: Option<ResizeCursor>,
    /// Whether a resize may pull rows out of scrollback.
    pub pull_scrollback: bool,
    /// Rows to reflow as blank rows.
    pub blank: Option<ResizeBlank>,
}

impl Default for Resize {
    fn default() -> Self {
        Self {
            cols: None,
            rows: None,
            reflow: true,
            cursor: None,
            pull_scrollback: true,
            blank: None,
        }
    }
}

impl Resize {
    /// A resize that changes only rows and does not reflow.
    pub fn rows(rows: CellCountInt) -> Self {
        Self {
            rows: Some(rows),
            reflow: false,
            ..Self::default()
        }
    }

    /// A resize that changes only columns and does not reflow.
    pub fn cols(cols: CellCountInt) -> Self {
        Self {
            cols: Some(cols),
            reflow: false,
            ..Self::default()
        }
    }
}

/// The cursor position for a resize.
#[derive(Debug, Clone, Copy)]
pub struct ResizeCursor {
    /// Column.
    pub x: CellCountInt,
    /// Row in the active area.
    pub y: CellCountInt,
    /// Optional tracked cursor pin.
    pub pin: Option<PinId>,
}

/// Rows to reflow as blank rows.
#[derive(Debug, Clone, Copy)]
pub struct ResizeBlank {
    /// First row, tracked.
    pub start: PinId,
    /// Which rows to blank.
    pub extent: ResizeBlankExtent,
}

/// The extent of a blank-row reflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeBlankExtent {
    /// Only the start row.
    Row,
    /// The start row and every row below.
    ToBottom,
}

/// Failure to resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeError {
    /// Allocation failure.
    OutOfMemory,
}

impl From<PageError> for ResizeError {
    fn from(value: PageError) -> Self {
        match value {
            PageError::OutOfMemory => Self::OutOfMemory,
            PageError::OutOfSize | PageError::OutOfSpace => Self::OutOfMemory,
        }
    }
}

impl PageList {
    /// Resize the page list.
    pub fn resize(&mut self, opts: Resize) -> Result<(), ResizeError> {
        self.page_compression.reset();
        self.page_compression.mark_activity();
        self.viewport_pin_row_offset = None;

        if !opts.reflow {
            self.resize_without_reflow(opts)?;
            let limits = self.limits;
            limits.enforce(self, LimitKey::Bytes, DestroyMode::Reclaim);
            limits.enforce(self, LimitKey::Lines, DestroyMode::Reclaim);
            return Ok(());
        }

        let old_limits = self.limits;
        self.limits.resize(
            opts.cols.unwrap_or(self.cols),
            opts.rows.unwrap_or(self.rows),
        );

        let result = self.resize_reflow(opts);
        if result.is_err() {
            self.limits = old_limits;
        }
        result?;

        if self.viewport == Viewport::Pin && self.pin_is_active(self.pin_get(self.viewport_pin)) {
            self.viewport = Viewport::Active;
        }

        let limits = self.limits;
        limits.enforce(self, LimitKey::Bytes, DestroyMode::Reclaim);
        limits.enforce(self, LimitKey::Lines, DestroyMode::Reclaim);
        self.assert_integrity();
        Ok(())
    }

    fn resize_reflow(&mut self, opts: Resize) -> Result<(), PageError> {
        let cols = opts.cols.unwrap_or(self.cols);
        match cols.cmp(&self.cols) {
            std::cmp::Ordering::Equal => self.resize_without_reflow(opts),

            std::cmp::Ordering::Greater => {
                // Grow rows after columns so unwrapping/reflow happens before
                // the no-reflow grow.
                self.resize_cols(cols, opts)?;
                self.resize_without_reflow(opts)
            }

            std::cmp::Ordering::Less => {
                // Shrink rows first so the column reflow sees the final active
                // area height.
                let old_active_top = self.total_rows - usize::from(self.rows);
                let mut copy = opts;
                copy.cols = Some(self.cols);
                self.resize_without_reflow(copy)?;

                let mut cols_opts = opts;
                if let Some(cursor) = cols_opts.cursor.as_mut() {
                    let screen_y = old_active_top + usize::from(cursor.y);
                    let new_active_top = self.total_rows - usize::from(self.rows);
                    if screen_y >= new_active_top {
                        cursor.y = (screen_y - new_active_top) as CellCountInt;
                    }
                }
                self.resize_cols(cols, cols_opts)
            }
        }
    }

    fn resize_cols(&mut self, cols: CellCountInt, opts: Resize) -> Result<(), PageError> {
        assert_ne!(cols, self.cols);

        let active_top = if !opts.pull_scrollback {
            Some(self.track_pin(self.get_top_left(Tag::Active)))
        } else {
            None
        };

        let preserved = self.prepare_preserved_cursor(opts.cursor)?;

        let result = self.resize_cols_inner(cols, opts, active_top, preserved.as_ref());

        if let Some(pin) = active_top {
            self.untrack_pin(pin);
        }
        if let Some(cursor) = preserved
            && cursor.untrack
        {
            self.untrack_pin(cursor.tracked_pin);
        }

        result
    }

    fn prepare_preserved_cursor(
        &mut self,
        cursor: Option<ResizeCursor>,
    ) -> Result<Option<SavedCursor>, PageError> {
        let Some(cursor) = cursor else {
            return Ok(None);
        };

        let pin = match cursor.pin {
            Some(id) => self.pin_get(id),
            None => match self.pin(Point::Active(Coordinate {
                x: cursor.x,
                y: u32::from(cursor.y),
            })) {
                Some(pin) => pin,
                None => return Ok(None),
            },
        };

        let active_pin = self.pin(Point::Active(Coordinate::default()));

        let mut wrapped = 0usize;
        if let Some(active_pin) = active_pin {
            if self.pin_before(pin, active_pin) {
                wrapped = 0;
            } else {
                let mut it = self.pin_row_iterator(pin, Direction::LeftUp, Some(active_pin));
                while let Some(next) = it.next(self) {
                    let rac = self.pin_row_and_cell(next);
                    if unsafe { (*rac.row).wrap_continuation() } {
                        wrapped += 1;
                    }
                }
            }
        }

        let (tracked_pin, untrack) = match cursor.pin {
            Some(id) => (id, false),
            None => (self.track_pin(pin), true),
        };

        Ok(Some(SavedCursor {
            tracked_pin,
            untrack,
            remaining_rows: usize::from(self.rows).saturating_sub(usize::from(cursor.y) + 1),
            wrapped_rows: wrapped,
        }))
    }

    fn resize_cols_inner(
        &mut self,
        cols: CellCountInt,
        opts: Resize,
        active_top: Option<PinId>,
        preserved: Option<&SavedCursor>,
    ) -> Result<(), PageError> {
        self.pause_integrity_checks(true);
        let result = self.resize_cols_reflow(cols, opts, active_top, preserved);
        self.pause_integrity_checks(false);
        result
    }

    fn resize_cols_reflow(
        &mut self,
        cols: CellCountInt,
        opts: Resize,
        active_top: Option<PinId>,
        preserved: Option<&SavedCursor>,
    ) -> Result<(), PageError> {
        self.cols = cols;

        let first_rewritten = {
            let first = self.first.expect("empty page list");
            let page = self.page(first);
            let cap = match page.capacity.adjust(page::Adjustment { cols: Some(cols) }) {
                Ok(cap) => cap,
                Err(_) => {
                    let mut cap = page.capacity;
                    cap.cols = cols;
                    cap.rows = page.size.rows.min(cap.rows);
                    cap
                }
            };
            let node = self.create_page_node(cap)?;
            self.page(node).size.rows = 1;
            node
        };

        let tl = self
            .pin(Point::Screen(Coordinate::default()))
            .expect("invalid top-left");
        let mut it = self.pin_row_iterator(tl, Direction::RightDown, None);

        let blank_start = opts.blank.map(|blank| (blank.start, blank.extent));
        let mut blanking = false;

        self.first = Some(first_rewritten);
        self.last = Some(first_rewritten);
        let mut cursor = ReflowCursor::init(self, first_rewritten);

        while let Some(row) = it.next(self) {
            if let Some((start, extent)) = blank_start {
                let pin = self.pin_get(start);
                if !blanking && pin.node == row.node && pin.y == row.y {
                    blanking = true;
                }
                if blanking && extent == ResizeBlankExtent::Row {
                    // Only this row is blanked.
                }
                if blanking {
                    cursor.reflow_blank_row(self, row)?;
                    if extent == ResizeBlankExtent::Row {
                        blanking = false;
                    }
                    if row.y as usize == self.node_rows(row.node) - 1 {
                        self.destroy_node(row.node);
                    }
                    continue;
                }
            }

            cursor.reflow_row(self, row, preserved.map(|c| c.tracked_pin))?;

            if row.y as usize == self.node_rows(row.node) - 1 {
                self.destroy_node(row.node);
            }
        }

        self.total_rows = cursor.total_rows;

        if self.total_rows < usize::from(self.rows) {
            for _ in self.total_rows..usize::from(self.rows) {
                self.grow()?;
            }
        }

        if self.viewport == Viewport::Pin && self.pin_is_active(self.pin_get(self.viewport_pin)) {
            self.viewport = Viewport::Active;
        }

        if let Some(pin) = active_top {
            if let Some(pt) = self.point_from_pin(Tag::Active, self.pin_get(pin)) {
                for _ in 0..pt.coord().y {
                    self.grow()?;
                }
            }
            return Ok(());
        }

        if let Some(saved) = preserved {
            let active_pt = match self.point_from_pin(Tag::Active, self.pin_get(saved.tracked_pin))
            {
                Some(pt) => pt.coord(),
                None => return Ok(()),
            };

            let active_pin = self.pin(Point::Active(Coordinate::default()));
            let mut wrapped = 0usize;
            let mut it = self.pin_row_iterator(
                self.pin_get(saved.tracked_pin),
                Direction::LeftUp,
                active_pin,
            );
            while let Some(next) = it.next(self) {
                let rac = self.pin_row_and_cell(next);
                if unsafe { (*rac.row).wrap_continuation() } {
                    wrapped += 1;
                }
            }

            let current = usize::from(self.rows).saturating_sub(active_pt.y as usize + 1);
            let mut req = saved.remaining_rows;
            req = req.saturating_sub(wrapped.saturating_sub(saved.wrapped_rows));
            req = req.saturating_sub(current);
            while req > 0 {
                self.grow()?;
                req -= 1;
            }
        }

        Ok(())
    }
}

/// Cursor state preserved across a column reflow.
struct SavedCursor {
    tracked_pin: PinId,
    untrack: bool,
    remaining_rows: usize,
    wrapped_rows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellWriteResult {
    Success,
    Repeat,
    SkipNext,
}

struct ReflowCursor {
    x: CellCountInt,
    y: CellCountInt,
    pending_wrap: bool,
    node: NodeId,
    page: *mut Page,
    page_row: *mut Row,
    page_cell: *mut PageCell,
    new_rows: usize,
    total_rows: usize,
    cap_memo: Option<(NodeId, Capacity)>,
}

impl ReflowCursor {
    fn init(list: &mut PageList, node: NodeId) -> Self {
        let page = list.page(node) as *mut Page;
        let row = unsafe { (*page).get_row(0) };
        let cell = unsafe { (*row).cells().ptr((*page).memory) };
        Self {
            x: 0,
            y: 0,
            pending_wrap: false,
            node,
            page,
            page_row: row,
            page_cell: cell,
            new_rows: 0,
            total_rows: list.node_rows(node),
            cap_memo: None,
        }
    }

    fn reflow_row(
        &mut self,
        list: &mut PageList,
        row: Pin,
        cursor_pin: Option<PinId>,
    ) -> Result<(), PageError> {
        let src_page = list.page(row.node) as *const Page;
        let src_row = unsafe { (*src_page).get_row(usize::from(row.y)) };
        let src_cells = unsafe { (*src_row).cells().ptr((*src_page).memory) };
        let src_cols = usize::from(unsafe { (*src_page).size.cols });

        // Text block rows use physical columns. Reflow ordinary lines around
        // them; Screen removes blocks whose rows would split before a shrink.
        let cells = unsafe { std::slice::from_raw_parts(src_cells, src_cols) };
        let block_row = cells.iter().any(|cell| cell.is_text_block());
        if block_row && self.new_rows == 0 && (self.x > 0 || self.pending_wrap) {
            self.new_rows = 1;
        }
        let mut cols_len = src_cols;
        let src_wrap = !block_row && unsafe { (*src_row).wrap() };
        if !src_wrap {
            while cols_len > 0 {
                let cell = unsafe { &*src_cells.add(cols_len - 1) };
                if !cell.is_empty() {
                    break;
                }
                cols_len -= 1;
            }
            if cols_len == 0
                && unsafe { (*src_row).semantic_prompt() } != page::SemanticPrompt::None
            {
                cols_len = 1;
            }
        }

        let dst_x = if self.new_rows > 0 || self.pending_wrap {
            0
        } else {
            usize::from(self.x)
        };
        let dst_cols = usize::from(unsafe { (*self.page).size.cols });

        let mut row_has_pins = false;
        for id in list.tracked_pins.clone() {
            let pin = list.pin_get(id);
            if pin.node != row.node || pin.y != row.y {
                continue;
            }
            row_has_pins = true;
            if block_row {
                list.pin_mut(id).x = pin.x.min((dst_cols - 1) as CellCountInt);
            }
            if Some(id) == cursor_pin {
                continue;
            }

            if usize::from(pin.x) >= cols_len {
                let clamped = usize::from(pin.x).min(dst_cols.saturating_sub(1 + dst_x));
                list.pin_mut(id).x = clamped as CellCountInt;
            }
            cols_len = cols_len.max(usize::from(list.pin_get(id).x) + 1);
        }

        if let Some(id) = cursor_pin {
            let pin = list.pin_get(id);
            if pin.node == row.node && pin.y == row.y {
                cols_len = cols_len.max(usize::from(pin.x) + 1);
            }
        }

        if cols_len == 0 {
            if !unsafe { (*src_row).wrap_continuation() } {
                self.new_rows += 1;
            }
            return Ok(());
        }

        let cap = self.compute_and_memoize_cap(src_page, row.node);

        while self.new_rows > 0 {
            self.cursor_scroll_or_new_page(list, cap)?;
            self.new_rows -= 1;
        }

        let src_continuation = !block_row && unsafe { (*src_row).wrap_continuation() };
        if !src_continuation
            || (!self.pending_wrap
                && (self.x == 0
                    || unsafe { (*self.page_row).semantic_prompt() } == page::SemanticPrompt::None))
        {
            self.copy_row_metadata(src_row);
        }

        let mut x = 0usize;
        while x < cols_len {
            if self.pending_wrap {
                unsafe { (*self.page_row).set_wrap(true) };
                self.cursor_scroll_or_new_page(list, cap)?;
                self.copy_row_metadata(src_row);
                unsafe { (*self.page_row).set_wrap_continuation(true) };
                if unsafe { (*self.page_row).semantic_prompt() } == page::SemanticPrompt::Prompt {
                    unsafe {
                        (*self.page_row)
                            .set_semantic_prompt(page::SemanticPrompt::PromptContinuation)
                    };
                }
            }

            if row_has_pins {
                for id in list.tracked_pins.clone() {
                    let pin = list.pin_get(id);
                    if pin.node != row.node || pin.y != row.y || usize::from(pin.x) != x {
                        continue;
                    }
                    let dest = list.pin_mut(id);
                    dest.node = self.node;
                    dest.x = self.x;
                    dest.y = self.y;
                }
            }

            let cell = unsafe { &*src_cells.add(x) };
            match self.write_cell(list, cell, src_page) {
                Ok(CellWriteResult::Success) => x += 1,
                Ok(CellWriteResult::SkipNext) => {
                    if row_has_pins {
                        for id in list.tracked_pins.clone() {
                            let pin = list.pin_get(id);
                            if pin.node != row.node || pin.y != row.y || usize::from(pin.x) != x + 1
                            {
                                continue;
                            }
                            let dest = list.pin_mut(id);
                            dest.node = self.node;
                            dest.x = self.x;
                            dest.y = self.y;
                        }
                    }
                    x += 2;
                }
                Ok(CellWriteResult::Repeat) => {}
                Err(IncreaseCapacityError::OutOfMemory) => {
                    return Err(PageError::OutOfMemory);
                }
                Err(IncreaseCapacityError::OutOfSpace) => {
                    if self.y == 0 {
                        x += 1;
                        self.cursor_forward();
                    } else {
                        self.move_last_row_to_new_page(list, cap)?;
                    }
                }
            }
        }

        if !src_wrap {
            self.new_rows += 1;
        }

        Ok(())
    }

    fn reflow_blank_row(&mut self, list: &mut PageList, row: Pin) -> Result<(), PageError> {
        let src_page = list.page(row.node) as *const Page;
        let src_row = unsafe { (*src_page).get_row(usize::from(row.y)) };

        if self.new_rows == 0 && (self.x > 0 || self.pending_wrap) {
            self.new_rows = 1;
        }

        let mut keep = unsafe { (*src_row).semantic_prompt() } != page::SemanticPrompt::None;
        if !keep {
            for id in list.tracked_pins.clone() {
                let pin = list.pin_get(id);
                if pin.node == row.node && pin.y == row.y {
                    keep = true;
                    break;
                }
            }
        }
        if !keep {
            self.new_rows += 1;
            return Ok(());
        }

        let cap = self.compute_and_memoize_cap(src_page, row.node);
        while self.new_rows > 0 {
            self.cursor_scroll_or_new_page(list, cap)?;
            self.new_rows -= 1;
        }

        self.copy_row_metadata(src_row);

        for id in list.tracked_pins.clone() {
            let pin = list.pin_get(id);
            if pin.node != row.node || pin.y != row.y {
                continue;
            }
            let dst = list.pin_mut(id);
            dst.node = self.node;
            dst.y = self.y;
            dst.x = dst.x.min(unsafe { (*self.page).size.cols } - 1);
        }

        self.new_rows += 1;
        Ok(())
    }

    fn compute_and_memoize_cap(&mut self, src_page: *const Page, src_node: NodeId) -> Capacity {
        if let Some((node, cap)) = self.cap_memo
            && node == src_node
        {
            return cap;
        }

        let cols = unsafe { (*self.page).size.cols };
        let cap =
            match unsafe { (*src_page).capacity }.adjust(page::Adjustment { cols: Some(cols) }) {
                Ok(cap) => cap,
                Err(_) => {
                    let mut cap = unsafe { (*src_page).capacity };
                    cap.cols = cols;
                    cap.rows = unsafe { (*src_page).size.rows }.min(STD_CAPACITY.rows);
                    cap
                }
            };
        self.cap_memo = Some((src_node, cap));
        cap
    }

    fn write_cell(
        &mut self,
        list: &mut PageList,
        cell: &PageCell,
        src_page: *const Page,
    ) -> Result<CellWriteResult, IncreaseCapacityError> {
        let page_cols = unsafe { (*self.page).size.cols };

        match cell.content_tag() {
            page::ContentTag::Codepoint | page::ContentTag::CodepointGrapheme => {
                match cell.wide() {
                    page::Wide::Narrow => unsafe { *self.page_cell = *cell },
                    page::Wide::Wide => {
                        if page_cols > 1 {
                            if self.x == page_cols - 1 {
                                unsafe {
                                    *self.page_cell = PageCell::default();
                                    (*self.page_cell).set_wide(page::Wide::SpacerHead);
                                }
                                self.cursor_forward();
                                return Ok(CellWriteResult::Repeat);
                            }
                            unsafe { *self.page_cell = *cell };
                        } else {
                            unsafe {
                                *self.page_cell = PageCell::default();
                            }
                            self.cursor_forward();
                            return Ok(CellWriteResult::SkipNext);
                        }
                    }
                    page::Wide::SpacerTail => {
                        if page_cols > 1 {
                            unsafe { *self.page_cell = *cell };
                        } else {
                            return Ok(CellWriteResult::Success);
                        }
                    }
                    page::Wide::SpacerHead => return Ok(CellWriteResult::Success),
                }

                unsafe {
                    (*self.page_cell).set_content_tag(page::ContentTag::Codepoint);
                    (*self.page_cell).set_hyperlink(false);
                    (*self.page_cell).set_style_id(style::DEFAULT_ID);
                }

                if cell.codepoint() == PLACEHOLDER {
                    unsafe { (*self.page_row).set_kitty_virtual_placeholder(true) };
                }
            }

            page::ContentTag::BgColorPalette | page::ContentTag::BgColorRgb => {
                unsafe { *self.page_cell = *cell };
                self.cursor_forward();
                return Ok(CellWriteResult::Success);
            }
        }

        if cell.has_grapheme() {
            let cps = unsafe { (*src_page).lookup_grapheme_raw(cell) }
                .expect("missing grapheme data")
                .to_vec();

            loop {
                if unsafe { (*self.page).grapheme_count() }
                    >= unsafe { (*self.page).grapheme_capacity() }
                {
                    self.increase_capacity(list, Some(IncreaseCapacity::GraphemeBytes))?;
                }

                match unsafe { (*self.page).set_graphemes(self.page_row, self.page_cell, &cps) } {
                    Ok(()) => break,
                    Err(_) => {
                        self.increase_capacity(list, Some(IncreaseCapacity::GraphemeBytes))?
                    }
                }
            }
        }

        if cell.is_hyperlink() {
            let src_id =
                unsafe { (*src_page).lookup_hyperlink(cell) }.expect("missing hyperlink ID");
            let src_link = unsafe { *(*src_page).hyperlink_set.get((*src_page).memory, src_id) };

            let dst_id = loop {
                if unsafe { (*self.page).hyperlink_count() }
                    >= unsafe { (*self.page).hyperlink_capacity() }
                {
                    self.increase_capacity(list, Some(IncreaseCapacity::HyperlinkCells))?;
                }

                let dst_link = loop {
                    if !self.hyperlink_strings_fit(&src_link) {
                        self.increase_capacity(list, Some(IncreaseCapacity::StringBytes))?;
                        continue;
                    }
                    match src_link.dupe(unsafe { &*src_page }, unsafe { &mut *self.page }) {
                        Ok(link) => break link,
                        Err(_) => {
                            self.increase_capacity(list, Some(IncreaseCapacity::StringBytes))?
                        }
                    }
                };

                let ctx = hyperlink::SetContext {
                    memory: unsafe { (*self.page).memory },
                    string_alloc: Some(unsafe { &mut (*self.page).string_alloc as *mut _ }),
                    src_memory: None,
                };
                match unsafe {
                    (*self.page).hyperlink_set.add_with_id_context(
                        (*self.page).memory,
                        dst_link,
                        src_id,
                        ctx,
                    )
                } {
                    Ok(id) => break id.unwrap_or(src_id),
                    Err(err) => {
                        dst_link.free(unsafe { &mut *self.page });
                        match err {
                            super::ref_counted_set::AddError::OutOfMemory => self
                                .increase_capacity(list, Some(IncreaseCapacity::HyperlinkBytes))?,
                            super::ref_counted_set::AddError::NeedsRehash => {
                                self.increase_capacity(list, None)?
                            }
                        }
                    }
                }
            };

            loop {
                match unsafe { (*self.page).set_hyperlink(self.page_row, self.page_cell, dst_id) } {
                    Ok(()) => break,
                    Err(_) => {
                        self.increase_capacity(list, Some(IncreaseCapacity::HyperlinkCells))?
                    }
                }
            }
        }

        if cell.has_styling() {
            let style = unsafe { *(*src_page).styles.get((*src_page).memory, cell.style_id()) };

            loop {
                match unsafe {
                    (*self.page)
                        .styles
                        .add_with_id((*self.page).memory, style, cell.style_id())
                } {
                    Ok(id) => {
                        unsafe {
                            (*self.page_row).set_styled(true);
                            (*self.page_cell).set_style_id(id.unwrap_or_else(|| cell.style_id()));
                        }
                        break;
                    }
                    Err(err) => match err {
                        super::ref_counted_set::AddError::OutOfMemory => {
                            self.increase_capacity(list, Some(IncreaseCapacity::Styles))?
                        }
                        super::ref_counted_set::AddError::NeedsRehash => {
                            self.increase_capacity(list, None)?
                        }
                    },
                }
            }
        }

        self.cursor_forward();
        Ok(CellWriteResult::Success)
    }

    fn hyperlink_strings_fit(&mut self, src_link: &hyperlink::PageEntry) -> bool {
        let page = unsafe { &mut *self.page };
        let uri_buf = match unsafe { page.string_alloc.alloc::<u8>(page.memory, src_link.uri.len) }
        {
            Ok(buf) => buf,
            Err(_) => return false,
        };
        unsafe {
            page.string_alloc.free(page.memory, uri_buf);
        }

        if let hyperlink::PageEntryId::Explicit(slice) = src_link.id
            && slice.len > 0
        {
            let id_buf = match unsafe { page.string_alloc.alloc::<u8>(page.memory, slice.len) } {
                Ok(buf) => buf,
                Err(_) => return false,
            };
            unsafe { page.string_alloc.free(page.memory, id_buf) };
        }
        true
    }

    fn bottom(&self) -> bool {
        self.y == unsafe { (*self.page).capacity.rows } - 1
    }

    fn cursor_forward(&mut self) {
        let cols = unsafe { (*self.page).size.cols };
        if self.x == cols - 1 {
            self.pending_wrap = true;
        } else {
            self.page_cell = unsafe { self.page_cell.add(1) };
            self.x += 1;
        }
    }

    fn cursor_scroll(&mut self) {
        let page = unsafe { &mut *self.page };
        assert_eq!(self.y, page.size.rows - 1);
        assert!(page.size.rows < page.capacity.rows);
        page.size.rows += 1;
        self.page_row = unsafe { self.page_row.add(1) };
        self.page_cell = unsafe { (*self.page_row).cells().ptr(page.memory) };
        self.pending_wrap = false;
        self.x = 0;
        self.y += 1;
    }

    fn cursor_new_page(&mut self, list: &mut PageList, cap: Capacity) -> Result<(), PageError> {
        let new_rows = self.new_rows;
        let node = list.create_page_node(cap)?;
        list.page(node).size.rows = 1;
        list.link_insert_after(self.node, node);

        *self = Self::init(list, node);
        self.new_rows = new_rows;
        Ok(())
    }

    fn cursor_scroll_or_new_page(
        &mut self,
        list: &mut PageList,
        cap: Capacity,
    ) -> Result<(), PageError> {
        let new_total = self.total_rows + 1;
        if self.bottom() {
            self.cursor_new_page(list, cap)?;
        } else {
            self.cursor_scroll();
        }
        self.total_rows = new_total;
        Ok(())
    }

    fn cursor_absolute(&mut self, x: CellCountInt, y: CellCountInt) {
        assert!(x < unsafe { (*self.page).size.cols });
        assert!(y < unsafe { (*self.page).size.rows });

        self.page_row = unsafe { (*self.page).get_row(usize::from(y)) };
        self.page_cell = unsafe {
            (*self.page_row)
                .cells()
                .ptr((*self.page).memory)
                .add(usize::from(x))
        };
        self.pending_wrap = false;
        self.x = x;
        self.y = y;
    }

    fn copy_row_metadata(&mut self, other: *const Row) {
        unsafe {
            (*self.page_row).set_semantic_prompt((*other).semantic_prompt());
        }
    }

    fn increase_capacity(
        &mut self,
        list: &mut PageList,
        adjustment: Option<IncreaseCapacity>,
    ) -> Result<(), IncreaseCapacityError> {
        let old_x = self.x;
        let old_y = self.y;
        let old_total = self.total_rows;

        list.pause_integrity_checks(true);
        let result = list.increase_capacity(self.node, adjustment);
        list.pause_integrity_checks(false);

        let node = result?;
        *self = Self::init(list, node);
        self.cursor_absolute(old_x, old_y);
        self.total_rows = old_total;
        Ok(())
    }

    fn move_last_row_to_new_page(
        &mut self,
        list: &mut PageList,
        cap: Capacity,
    ) -> Result<(), PageError> {
        assert_eq!(self.y, unsafe { (*self.page).size.rows } - 1);
        assert!(!self.pending_wrap);

        let old_node = self.node;
        let old_row = usize::from(self.y);
        let old_x = self.x;
        let old_total = self.total_rows;

        self.cursor_new_page(list, cap)?;

        let copy_result = {
            let (old_page, new_page) = list.pages_mut(old_node, self.node);
            new_page.clone_row_from(old_page, 0, old_row)
        };
        if copy_result.is_err() {
            panic!("unexpected copy row failure");
        }

        for id in list.tracked_pins.clone() {
            let pin = list.pin_get(id);
            if pin.node != old_node || pin.y as usize != list.node_rows(old_node) - 1 {
                continue;
            }
            let dest = list.pin_mut(id);
            dest.node = self.node;
            dest.y = self.y;
        }

        {
            let old_page = list.page(old_node);
            old_page.reset_row_at(old_row);
            old_page.size.rows -= 1;
        }
        if list.node_rows(old_node) == 0 {
            list.unlink(old_node);
            list.destroy_node(old_node);
        }

        self.cursor_absolute(old_x, 0);
        self.total_rows = old_total;
        Ok(())
    }
}

impl PageList {
    fn resize_without_reflow(&mut self, opts: Resize) -> Result<(), PageError> {
        let old_limits = self.limits;
        if !opts.reflow {
            self.limits.resize(
                opts.cols.unwrap_or(self.cols),
                opts.rows.unwrap_or(self.rows),
            );
        }

        let result = self.resize_without_reflow_inner(opts);
        if result.is_err() {
            self.limits = old_limits;
        }
        result
    }

    fn resize_without_reflow_inner(&mut self, opts: Resize) -> Result<(), PageError> {
        if let Some(cols) = opts.cols {
            let old_total_rows = self.total_rows;
            match cols.cmp(&self.cols) {
                std::cmp::Ordering::Equal => {}

                std::cmp::Ordering::Less => {
                    let old_cols = self.cols;
                    let mut it = self.page_iterator(
                        Direction::RightDown,
                        Point::Screen(Coordinate::default()),
                        None,
                    );
                    while let Some(chunk) = it.next(self) {
                        let rows = self.node_rows(chunk.node);
                        let page = self.page(chunk.node);
                        for i in 0..rows {
                            let row = page.get_row(i);
                            let cells = unsafe { page.get_cells(row) };
                            let start = if cells[usize::from(cols) - 1].wide() == page::Wide::Wide {
                                usize::from(cols) - 1
                            } else {
                                usize::from(cols)
                            };
                            unsafe {
                                page.clear_cells(
                                    row,
                                    start,
                                    usize::from(old_cols),
                                    PageCell::default(),
                                )
                            };
                        }
                        page.size.cols = cols;
                    }

                    for id in self.tracked_pins.clone() {
                        let pin = self.pin_mut(id);
                        if pin.x >= cols {
                            pin.x = cols - 1;
                        }
                    }
                    self.cols = cols;
                }

                std::cmp::Ordering::Greater => {
                    let old_cols = self.cols;
                    let mut it = self.page_iterator(
                        Direction::RightDown,
                        Point::Screen(Coordinate::default()),
                        None,
                    );
                    while let Some(chunk) = it.next(self) {
                        self.cols = old_cols;
                        self.resize_grow_cols(chunk, cols)?;
                    }
                    self.cols = cols;
                }
            }
            assert_eq!(self.total_rows, old_total_rows);
        }

        if let Some(rows) = opts.rows {
            match rows.cmp(&self.rows) {
                std::cmp::Ordering::Equal => {}

                std::cmp::Ordering::Less => {
                    let trimmed = self.trim_trailing_blank_rows(usize::from(self.rows - rows));
                    self.total_rows = self.total_rows.saturating_sub(trimmed);
                    self.rows = rows;
                }

                std::cmp::Ordering::Greater => {
                    self.pause_integrity_checks(true);

                    let pull = if !opts.pull_scrollback {
                        false
                    } else {
                        match opts.cursor {
                            Some(cursor) => cursor.y >= self.rows - 1,
                            None => true,
                        }
                    };

                    if !pull {
                        let delta = rows - self.rows;
                        self.rows = rows;
                        for _ in 0..delta {
                            self.grow()?;
                        }
                    } else {
                        self.rows = rows;
                        let mut count = 0usize;
                        let mut current = self.first;
                        while let Some(id) = current {
                            count += self.node_rows(id);
                            if count >= usize::from(rows) {
                                break;
                            }
                            current = self.node(id).next;
                        }
                        if current.is_none() {
                            for _ in count..usize::from(rows) {
                                self.grow()?;
                            }
                        }
                        if self.viewport == Viewport::Pin
                            && self.pin_is_active(self.pin_get(self.viewport_pin))
                        {
                            self.viewport = Viewport::Active;
                        }
                    }

                    self.pause_integrity_checks(false);
                }
            }

            assert_eq!(self.total_rows(), self.total_rows);
        }

        Ok(())
    }

    fn resize_grow_cols(&mut self, chunk: Chunk, cols: CellCountInt) -> Result<(), PageError> {
        assert!(cols > self.cols);
        let old_cols = self.cols;
        let page_cap = self.node_capacity(chunk.node);
        let page_rows = self.node_rows(chunk.node);

        self.cols = cols;

        if page_cap.cols >= cols {
            let mut fast = true;
            {
                let page = self.page(chunk.node);
                for y in 0..page_rows {
                    let row = page.get_row(y);
                    let cells = unsafe { page.get_cells(row) };
                    if cells[usize::from(old_cols) - 1].wide() == page::Wide::SpacerHead {
                        fast = false;
                        break;
                    }
                }
                if fast {
                    page.size.cols = cols;
                    return Ok(());
                }
            }
        }

        let cap = match page_cap.adjust(page::Adjustment { cols: Some(cols) }) {
            Ok(cap) => cap,
            Err(_) => {
                let mut cap = page_cap;
                cap.cols = cols;
                cap.rows = page_rows.min(usize::from(cap.rows)) as CellCountInt;
                cap
            }
        };

        let mut copied = 0usize;

        // Fill the previous page's spare rows first when possible.
        if let Some(prev) = self.node(chunk.node).prev {
            let prev_page_rows = self.node_rows(prev);
            let prev_cap_rows = usize::from(self.node_capacity(prev).rows);
            if prev_page_rows < prev_cap_rows {
                let len = (prev_cap_rows - prev_page_rows).min(page_rows);
                let prev_start = prev_page_rows;
                {
                    for i in 0..len {
                        let copy = {
                            let (src_page, prev_page) = self.pages_mut(chunk.node, prev);
                            prev_page.size.rows += 1;
                            prev_page.clone_row_from(src_page, prev_start + i, i)
                        };
                        if copy.is_err() {
                            let prev_page = self.page(prev);
                            prev_page.reset_row_at(prev_page.size.rows as usize - 1);
                            prev_page.size.rows -= 1;
                            break;
                        }
                        copied += 1;
                    }
                }

                for id in self.tracked_pins.clone() {
                    let pin = self.pin_mut(id);
                    if pin.node == chunk.node && usize::from(pin.y) < copied {
                        pin.node = prev;
                        pin.y += prev_start as CellCountInt;
                    }
                }
            }
        }

        while copied < page_rows {
            let (new_node, item_size) =
                create_page_ext(&mut self.pool, cap, false, &mut self.page_serial)?;
            self.page_size += item_size;
            {
                let y_start = copied;
                let len = usize::from(cap.rows).min(page_rows - y_start);
                for i in 0..len {
                    let copy = {
                        let (src_page, new_page) = self.pages_mut(chunk.node, new_node);
                        new_page.size.rows += 1;
                        new_page.clone_row_from(src_page, i, y_start + i)
                    };
                    if copy.is_err() {
                        self.page(new_node).size.rows -= 1;
                        break;
                    }
                    copied += 1;
                }
            }
            let y_start = copied.saturating_sub(self.node_rows(new_node));
            let y_end = copied;
            let new_cols = self.node_cols(new_node);
            self.page(new_node).size.cols = new_cols as CellCountInt;

            self.link_insert_before(chunk.node, new_node);

            for id in self.tracked_pins.clone() {
                let pin = self.pin_mut(id);
                if pin.node == chunk.node
                    && usize::from(pin.y) >= y_start
                    && usize::from(pin.y) < y_end
                {
                    pin.node = new_node;
                    pin.y -= y_start as CellCountInt;
                }
            }
        }

        self.unlink(chunk.node);
        self.destroy_node(chunk.node);
        Ok(())
    }

    /// Clone a region of the page list into a new page list.
    pub fn clone_region(&mut self, mut opts: CloneOptions<'_>) -> Result<Self, PageError> {
        let mut it = self.page_iterator(Direction::RightDown, opts.top, opts.bot);
        let mut pool = MemoryPool::new();
        let viewport_pin = pool.alloc_pin(Pin::new(NodeId(0)));
        let mut tracked_pins = Vec::with_capacity(PIN_PREHEAT);
        tracked_pins.push(viewport_pin);

        let mut first = None;
        let mut last = None;
        let mut page_serial = 0u64;
        let mut page_size = 0usize;
        let mut total_rows = 0usize;

        while let Some(chunk) = it.next(self) {
            let cap = self.node_capacity(chunk.node);
            let (node, item_size) = create_page_ext(&mut pool, cap, false, &mut page_serial)?;
            link_append(&mut pool, &mut first, &mut last, node);
            page_size += item_size;

            let rows = usize::from(chunk.end - chunk.start);
            let cols = self.node_cols(chunk.node);
            {
                let dst = pool.node_mut(node).page();
                dst.size.rows = rows as CellCountInt;
                dst.size.cols = cols as CellCountInt;
                let src = &*self.page(chunk.node);
                dst.clone_from(src, usize::from(chunk.start), usize::from(chunk.end))
                    .expect("clone_from failed");
                dst.dirty = src.dirty;
            }

            total_rows += rows;

            if let Some(remap) = opts.tracked_pins.as_deref_mut() {
                for &pin_id in &self.tracked_pins {
                    let pin = self.pin_get(pin_id);
                    if pin.node != chunk.node || !(chunk.start..chunk.end).contains(&pin.y) {
                        continue;
                    }
                    let mut new_pin = pin;
                    new_pin.node = node;
                    new_pin.y -= chunk.start;
                    let new_pin_id = pool.alloc_pin(new_pin);
                    remap.insert(pin_id, new_pin_id);
                    tracked_pins.push(new_pin_id);
                }
            }
        }

        let first_node = first.expect("clone has no pages");
        pool.pins[viewport_pin.0] = Some(Pin::new(first_node));

        let mut limits = Limits::init(self.cols, self.rows);
        limits.set(
            LimitKey::Bytes,
            (self.limits.bytes.explicit != usize::MAX).then_some(self.limits.bytes.explicit),
        );
        limits.set(
            LimitKey::Lines,
            (self.limits.lines.explicit != usize::MAX).then_some(self.limits.lines.explicit),
        );

        let mut result = Self {
            pool,
            first: Some(first_node),
            last,
            page_serial,
            page_serial_epoch: 0,
            page_size,
            page_compression: IncrementalCompressionState::default(),
            compression_overscan: (0, 0),
            recycle_node: None,
            grow_hints: [None; GROW_HINT_PAGES],
            grow_hint_next: 0,
            limits,
            total_rows,
            tracked_pins,
            viewport: Viewport::Active,
            viewport_pin,
            viewport_pin_row_offset: None,
            cols: self.cols,
            rows: self.rows,
            pause_integrity_checks: 0,
            deinited: false,
        };

        if total_rows < usize::from(self.rows) {
            let len = usize::from(self.rows) - total_rows;
            for _ in 0..len {
                result.grow()?;
                let last = result.last.expect("empty clone");
                let rows = result.node_rows(last);
                let cols = result.node_cols(last);
                let page = result.page(last);
                let row = page.get_row(rows - 1);
                unsafe { page.clear_cells(row, 0, cols, PageCell::default()) };
            }
            result.total_rows = usize::from(result.rows);
        }

        let limits = result.limits;
        limits.enforce(&mut result, LimitKey::Lines, DestroyMode::Reclaim);
        result.assert_integrity();
        Ok(result)
    }
}

/// Options for [`PageList::clone_region`].
pub struct CloneOptions<'a> {
    /// Top point (inclusive). The x coordinate is ignored.
    pub top: Point,
    /// Bottom point (inclusive), or null for the tag's bottom.
    pub bot: Option<Point>,
    /// If set, tracked pins inside the region are remapped.
    pub tracked_pins: Option<&'a mut TrackedPinsRemap>,
}

impl<'a> CloneOptions<'a> {
    /// Clone from `top` to the bottom of its region.
    pub const fn new(top: Point) -> Self {
        Self {
            top,
            bot: None,
            tracked_pins: None,
        }
    }
}

/// A mapping from old tracked pin ids to cloned tracked pin ids.
pub type TrackedPinsRemap = std::collections::HashMap<PinId, PinId>;

/// Alias matching Ghostty's `PageList.Clone` options name.
pub type Clone<'a> = CloneOptions<'a>;

impl PageList {
    /// Clone a region of the page list.
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&mut self, opts: Clone<'_>) -> Result<Self, PageError> {
        self.clone_region(opts)
    }
}

/// One PageList-pooled page which has not yet joined the live page sequence.
pub struct PageAllocation<'a> {
    destination: &'a mut PageList,
    node: Option<NodeId>,
}

/// Where a finalized allocation is inserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationLocation {
    /// Prepend the page at the oldest history position.
    Prepend,
}

/// Options for [`PageAllocation::finalize`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FinalizeOptions {
    /// Compress the page after insertion unless it is visible.
    pub compress: bool,
}

/// Failure to finalize a detached page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeError {
    /// The page has zero rows or columns.
    InvalidPageDimensions,
    /// Total row count overflowed.
    RowCountOverflow,
    /// Page byte count overflowed.
    PageSizeOverflow,
    /// The page would exceed the byte limit.
    MaxSizeExceeded,
    /// The page would exceed the line limit.
    MaxLinesExceeded,
}

impl<'a> PageAllocation<'a> {
    /// Return the fresh page storage for the caller to populate.
    pub fn page(&mut self) -> &mut Page {
        self.destination
            .page(self.node.expect("allocation has no page"))
    }

    /// Release an uncommitted page back to the pool.
    pub fn deinit(&mut self) {
        let Some(node) = self.node.take() else {
            return;
        };
        self.destination
            .destroy_node_ext(node, DestroyMode::Reclaim, false);
    }

    /// Finalize the page and transfer ownership to the page list.
    pub fn finalize(
        &mut self,
        location: AllocationLocation,
        options: FinalizeOptions,
    ) -> Result<(), FinalizeError> {
        match location {
            AllocationLocation::Prepend => self.prepend(options),
        }
    }

    fn prepend(&mut self, options: FinalizeOptions) -> Result<(), FinalizeError> {
        let node = self.node.expect("allocation has no page");
        let destination = &mut *self.destination;
        if destination.node_cols(node) == 0 || destination.node_rows(node) == 0 {
            return Err(FinalizeError::InvalidPageDimensions);
        }

        let total_rows = destination
            .total_rows
            .checked_add(destination.node_rows(node))
            .ok_or(FinalizeError::RowCountOverflow)?;
        let node_size = match destination.node(node).owned {
            Owned::Pool => std_size(),
            Owned::Heap => destination.node(node).raw_len(),
        };
        let page_size = destination
            .page_size
            .checked_add(node_size)
            .ok_or(FinalizeError::PageSizeOverflow)?;

        if page_size > destination.limits.max(LimitKey::Bytes) {
            return Err(FinalizeError::MaxSizeExceeded);
        }
        if total_rows - usize::from(destination.rows) > destination.limits.max(LimitKey::Lines) {
            return Err(FinalizeError::MaxLinesExceeded);
        }

        destination.link_prepend(node);
        destination.page_size = page_size;
        destination.total_rows = total_rows;
        if destination.viewport == Viewport::Pin {
            let added = destination.node_rows(node);
            if let Some(offset) = destination.viewport_pin_row_offset.as_mut() {
                *offset += added;
            }
        }
        destination.page_compression.mark_activity();
        destination.assert_integrity();
        self.node = None;

        if options.compress
            && terminal_mem::can_reclaim(terminal_mem::DecommitMode::Strict)
            && destination.compression_viewport_start(destination.get_top_left(Tag::Viewport))
                != node
        {
            let _ = destination.compress_page(node);
        }
        Ok(())
    }
}

impl Drop for PageAllocation<'_> {
    fn drop(&mut self) {
        self.deinit();
    }
}

impl PageList {
    /// Allocate a detached page using the page list's pool.
    pub fn allocate_page(&mut self, capacity: Capacity) -> Result<PageAllocation<'_>, PageError> {
        let (node, _) = create_page_ext(&mut self.pool, capacity, false, &mut self.page_serial)?;
        Ok(PageAllocation {
            destination: self,
            node: Some(node),
        })
    }
}

const INCREMENTAL_COMPRESSION_MAX_INSPECTED: usize = 8;

/// Iterate complete historical pages that do not intersect the viewport.
#[derive(Debug, Clone, Copy)]
struct CompressionIterator {
    current: Option<NodeId>,
    active: NodeId,
    viewport_first: NodeId,
    viewport_last: NodeId,
}

impl CompressionIterator {
    fn init(list: &PageList) -> Self {
        let first = list.first.expect("empty page list");
        let active = list.get_top_left(Tag::Active);
        let last = list.last.expect("empty page list");
        let (top, viewport_last) = if list.viewport == Viewport::Active {
            (active, last)
        } else {
            let top = list.get_top_left(Tag::Viewport);
            let below = usize::from(list.compression_overscan.1);
            let bottom = list.pin_down(top, usize::from(list.rows) - 1 + below);
            (top, bottom.map_or(last, |pin| pin.node))
        };
        Self {
            current: Some(first),
            active: active.node,
            viewport_first: list.compression_viewport_start(top),
            viewport_last,
        }
    }

    fn same_bounds(&self, other: &Self) -> bool {
        self.active == other.active
            && self.viewport_first == other.viewport_first
            && self.viewport_last == other.viewport_last
    }

    fn resume(list: &PageList) -> Self {
        let state = &list.page_compression;
        let mut it = Self::init(list);
        // Allocations and layout changes advance page_serial; unlink clears
        // the cache. Ordinary output within the tail page needs no rescan.
        if let Some(saved) = state.resume
            && list.page_serial == state.next_serial
            && saved.same_bounds(&it)
        {
            return saved;
        }

        // After an edit, preserve progress only if the old marker is still
        // eligible and no newer page precedes it.
        if let Some(last_serial) = state.last_serial {
            while let Some(node) = it.next(list) {
                let serial = list.node(node).serial;
                if serial >= state.next_serial {
                    break;
                }
                if serial == last_serial {
                    return it;
                }
            }
            it.current = list.first;
        }
        it
    }

    fn next(&mut self, list: &PageList) -> Option<NodeId> {
        while let Some(current) = self.current {
            if current == self.active {
                return None;
            }

            if current == self.viewport_first {
                while self.current != Some(self.active) && self.current != Some(self.viewport_last)
                {
                    self.current = list.node(self.current.expect("viewport node")).next;
                }
                if self.current == Some(self.active) {
                    return None;
                }
                self.current = list.node(self.current.expect("viewport node")).next;
                continue;
            }

            self.current = list.node(current).next;
            return Some(current);
        }
        None
    }

    fn done(&self) -> bool {
        self.current == Some(self.active)
    }
}

/// The raw representation overhead of a compressed page.
const fn compression_overhead() -> usize {
    (std::mem::size_of::<CompressedPage>() - std::mem::size_of::<Page>())
        + 2 * std::mem::size_of::<usize>()
}

struct CompressionScratch {
    output: Box<[u8]>,
    table: Box<lz4::HashTable>,
}

impl CompressionScratch {
    fn new(size: usize) -> Self {
        Self {
            output: vec![0; size].into_boxed_slice(),
            table: Box::new([0; lz4::HASH_TABLE_SIZE]),
        }
    }

    fn encode(&mut self, bytes: &[u8]) -> Option<Box<[u8]>> {
        // Even with a larger workspace, require a net saving for this page.
        let limit = bytes.len().checked_sub(compression_overhead() + 1)?;
        let output = &mut self.output[..limit];
        let len = lz4::compress(bytes, output, &mut self.table).ok()?;
        Some(Box::from(&output[..len]))
    }
}

fn compress_page_bytes(bytes: &[u8]) -> Option<Box<[u8]>> {
    // Retain at most one standard workspace across all panes. Never wait for
    // another terminal's compression while holding the current terminal lock.
    static SCRATCH: std::sync::Mutex<Option<CompressionScratch>> = std::sync::Mutex::new(None);
    let size = std_size();
    if bytes.len() <= size
        && let Ok(mut slot) = SCRATCH.try_lock()
    {
        return slot
            .get_or_insert_with(|| CompressionScratch::new(size))
            .encode(bytes);
    }
    CompressionScratch::new(bytes.len()).encode(bytes)
}

impl PageList {
    // Compression operates on whole pages. Motion within the same captured
    // pages neither needs a new sweep nor invalidates a partially finished one.
    fn check_compression_viewport(&mut self, before: CompressionIterator) {
        if !before.same_bounds(&CompressionIterator::init(self)) {
            self.page_compression.reset();
            self.page_compression.mark_activity();
        }
    }

    /// Keep the rows used for smooth scrolling resident with the viewport.
    /// Store counts rather than node IDs so a resize or prune can't leave a
    /// stale page reference. A smaller capture can make a page cold again.
    pub(super) fn set_compression_overscan(&mut self, above: CellCountInt, below: CellCountInt) {
        if self.compression_overscan != (above, below) {
            let before = CompressionIterator::init(self);
            self.compression_overscan = (above, below);
            self.check_compression_viewport(before);
        }
    }

    fn compression_viewport_start(&self, top: Pin) -> NodeId {
        let above = usize::from(self.compression_overscan.0);
        if above == 0 {
            return top.node;
        }
        self.pin_up(top, above)
            .map_or_else(|| self.first.expect("empty page list"), |pin| pin.node)
    }

    /// Give the newest cold page one compression attempt as output advances.
    /// The incremental sweep handles older pages and viewports in scrollback.
    pub(crate) fn compress_newly_cold(&mut self, last_attempt: &mut Option<u64>) {
        if self.viewport != Viewport::Active || self.first == self.last {
            return;
        }
        let first = self.compression_viewport_start(self.get_top_left(Tag::Active));
        if let Some(cold) = self.node(first).prev {
            let serial = self.node(cold).serial;
            if *last_attempt != Some(serial) {
                *last_attempt = Some(serial);
                self.compress_page(cold);
            }
        }
    }

    /// Compress eligible cold history pages.
    pub fn compress(&mut self, mode: CompressionMode) -> IncrementalCompressionResult {
        match mode {
            CompressionMode::Incremental => self.compress_incremental(),
            CompressionMode::Drain => loop {
                match self.compress_incremental() {
                    IncrementalCompressionResult::Pending => continue,
                    other => break other,
                }
            },
            CompressionMode::Full => {
                if !terminal_mem::can_reclaim(terminal_mem::DecommitMode::Strict) {
                    self.page_compression.reset();
                    return IncrementalCompressionResult::Unsupported;
                }
                self.compress_full();
                self.page_compression.reset();
                IncrementalCompressionResult::Complete
            }
        }
    }

    /// The compression activity generation.
    pub const fn compression_activity(&self) -> u64 {
        self.page_compression.activity_serial
    }

    fn compress_incremental(&mut self) -> IncrementalCompressionResult {
        if !terminal_mem::can_reclaim(terminal_mem::DecommitMode::Strict) {
            self.page_compression.reset();
            return IncrementalCompressionResult::Unsupported;
        }

        let mut it = CompressionIterator::resume(self);
        self.page_compression.next_serial = self.page_serial;

        let mut inspected = 0usize;
        while inspected < INCREMENTAL_COMPRESSION_MAX_INSPECTED {
            let Some(node) = it.next(self) else {
                break;
            };
            self.page_compression.last_serial = Some(self.node(node).serial);
            inspected += 1;

            if self.node(node).is_compressed() {
                continue;
            }

            if self.compress_page(node) {
                self.page_compression.did_compress = true;
            }
            break;
        }

        if !it.done() {
            self.page_compression.resume = Some(it);
            return IncrementalCompressionResult::Pending;
        }

        if !self.page_compression.verifying || self.page_compression.did_compress {
            let activity_serial = self.page_compression.activity_serial;
            self.page_compression = IncrementalCompressionState {
                verifying: true,
                activity_serial,
                ..IncrementalCompressionState::default()
            };
            return IncrementalCompressionResult::Pending;
        }

        self.page_compression.reset();
        IncrementalCompressionResult::Complete
    }

    fn compress_full(&mut self) {
        let mut it = CompressionIterator::init(self);
        while let Some(node) = it.next(self) {
            if self.node(node).is_compressed() {
                continue;
            }
            let _ = self.compress_page(node);
        }
    }

    fn compress_page(&mut self, id: NodeId) -> bool {
        if !terminal_mem::can_reclaim(terminal_mem::DecommitMode::Strict) {
            return false;
        }

        let Some(page) = self.page_if_resident(id) else {
            return false;
        };
        let raw_len = Page::layout(page.capacity).total_size;
        let ptr = std::ptr::NonNull::new(page.memory).expect("missing page backing");

        // SAFETY: the resident page owns `raw_len` bytes at `ptr`.
        let bytes = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), raw_len) };
        let Some(encoded) = compress_page_bytes(bytes) else {
            return false;
        };

        // SAFETY: the node owns the entire page range. It will only be read
        // after recommitting and decoding, or via a separate decoded page.
        if !unsafe { PageAlloc::discard(ptr, raw_len) } {
            return false;
        }

        let Some(Data::Resident(page)) = self.node_mut(id).data.take() else {
            unreachable!();
        };
        self.node_mut(id)
            .replace_data(Data::Compressed(CompressedPage {
                page,
                encoded,
                clear_dirty_on_decode: false,
            }));
        true
    }

    /// Return read-only page contents without changing this node's storage.
    ///
    /// Resident nodes are borrowed directly. Compressed nodes decode into an
    /// independently owned, page-aligned page; the compressed node remains
    /// compressed and its discarded mapping is not modified.
    pub fn page_preserving_state(&self, id: NodeId) -> Result<PreservedPage, PageError> {
        let mut scratch = PageScratch::default();
        scratch.read(self.node(id))?;
        Ok(match scratch.0 {
            Some(page) => PreservedPage::Owned(Box::new(page)),
            None => PreservedPage::Borrowed(id),
        })
    }

    /// A metadata-only snapshot of page backing storage.
    pub fn memory_stats(&self) -> MemoryStats {
        let mut result = MemoryStats::default();
        let mut current = self.first;
        while let Some(id) = current {
            let node = self.node(id);
            let raw_len = node.raw_len();
            let backing_len = match node.owned {
                Owned::Pool => std_size(),
                Owned::Heap => raw_len,
            };
            assert!(backing_len >= raw_len);
            result.raw_bytes += raw_len;

            match node.data.as_ref().expect("node has no data") {
                Data::Resident(_) => {
                    result.resident_pages += 1;
                    result.resident_raw_bytes += raw_len;
                    result.resident_backing_bytes += backing_len;
                }
                Data::Compressed(compressed) => {
                    result.compressed_pages += 1;
                    result.decommitted_raw_bytes += raw_len;
                    result.resident_backing_bytes += backing_len - raw_len;
                    result.encoded_bytes += compressed.encoded.len();
                }
            }

            current = node.next;
        }
        result
    }

    /// Summarized memory held by this page list.
    pub fn memory_usage(&self) -> MemoryUsage {
        let stats = self.memory_stats();
        MemoryUsage {
            pages: stats.resident_pages + stats.compressed_pages,
            virtual_bytes: self.page_size + self.pool.pages.len() * std_size(),
            resident_bytes: stats.estimated_resident_bytes(),
            compressed_pages: stats.compressed_pages,
            compressed_bytes: stats.encoded_bytes,
        }
    }

    /// Clear all dirty bits.
    pub fn clear_dirty(&mut self) {
        let mut current = self.first;
        while let Some(id) = current {
            match self.node_mut(id).data.as_mut().expect("node has no data") {
                Data::Resident(page) => clear_page_dirty(page),
                Data::Compressed(cold) => {
                    cold.page.dirty = false;
                    cold.clear_dirty_on_decode = true;
                }
            }
            current = self.node(id).next;
        }
    }

    /// True if a point is dirty.
    pub fn is_dirty(&mut self, pt: Point) -> bool {
        self.get_cell(pt)
            .map(|cell| cell.is_dirty(self))
            .unwrap_or(false)
    }

    /// Mark a point dirty.
    pub fn mark_dirty(&mut self, pt: Point) {
        if let Some(pin) = self.pin(pt) {
            self.pin_mark_dirty(pin);
        }
    }
}

/// Storage held by page nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStats {
    /// Resident pages.
    pub resident_pages: usize,
    /// Compressed pages.
    pub compressed_pages: usize,
    /// Logical bytes in all raw mappings.
    pub raw_bytes: usize,
    /// Resident raw mapping bytes.
    pub resident_raw_bytes: usize,
    /// Discarded raw mapping bytes.
    pub decommitted_raw_bytes: usize,
    /// Raw allocation bytes still physically resident.
    pub resident_backing_bytes: usize,
    /// Encoded bytes retained for compressed pages.
    pub encoded_bytes: usize,
}

fn clear_page_dirty(page: &mut Page) {
    page.dirty = false;
    for y in 0..usize::from(page.size.rows) {
        page.clear_row_dirty(y);
    }
}

impl MemoryStats {
    /// Estimated resident bytes after compression.
    pub const fn estimated_resident_bytes(self) -> usize {
        self.resident_backing_bytes + self.encoded_bytes
    }

    /// Estimated physical bytes avoided by compression.
    pub const fn estimated_savings(self) -> usize {
        self.decommitted_raw_bytes
            .saturating_sub(self.encoded_bytes)
    }
}

/// Memory held by a page list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Number of pages.
    pub pages: usize,
    /// Address-space bytes reserved for page memory.
    pub virtual_bytes: usize,
    /// Physical bytes used by pages.
    pub resident_bytes: usize,
    /// Number of compressed pages.
    pub compressed_pages: usize,
    /// Total encoded bytes of compressed pages.
    pub compressed_bytes: usize,
}

/// Build up a page list manually from a set of pages.
pub struct Builder {
    pool: MemoryPool,
    first: Option<NodeId>,
    last: Option<NodeId>,
    page_serial: u64,
    page_size: usize,
    options: Options,
    finished: bool,
}

impl Builder {
    /// Initialize an empty builder.
    pub fn init(options: Options) -> Result<Self, PageError> {
        Ok(Self {
            pool: MemoryPool::new(),
            first: None,
            last: None,
            page_serial: 0,
            page_size: 0,
            options,
            finished: false,
        })
    }

    /// Release all pages when restoration does not finish.
    pub fn deinit(&mut self) {
        if self.finished {
            return;
        }
        let mut current = self.first.take();
        self.last = None;
        while let Some(id) = current {
            let next = self.pool.node(id).next;
            let mut node = self.pool.take_node(id).expect("invalid node");
            let owned = node.owned;
            let mut page = node.take_page();
            free_page_alloc(&mut page, owned);
            self.pool.free_node(id);
            current = next;
        }
        self.pool.deinit();
        self.finished = true;
    }

    /// Allocate a page that the caller populates.
    pub fn allocate_page(&mut self, cap: Capacity) -> Result<NodeId, PageError> {
        let (id, item_size) = create_page_ext(&mut self.pool, cap, false, &mut self.page_serial)?;
        self.page_size += item_size;
        link_append(&mut self.pool, &mut self.first, &mut self.last, id);
        Ok(id)
    }

    /// Borrow a page in the builder.
    pub fn page(&mut self, id: NodeId) -> &mut Page {
        self.pool.node_mut(id).page()
    }

    /// Validate and transfer the pages into a live page list.
    pub fn finish(&mut self) -> Result<PageList, BuilderError> {
        if self.options.cols == 0 || self.options.rows == 0 {
            return Err(BuilderError::InvalidDimensions);
        }
        let first = self.first.ok_or(BuilderError::NoPages)?;

        let mut total_rows = 0usize;
        let mut current = Some(first);
        while let Some(id) = current {
            let node = self.pool.node(id);
            if node.cols() == 0 || node.rows() == 0 {
                return Err(BuilderError::InvalidPageDimensions);
            }
            total_rows += node.rows();
            current = node.next;
        }
        if total_rows < usize::from(self.options.rows) {
            return Err(BuilderError::InsufficientRows);
        }

        let active_top = {
            let mut rem = usize::from(self.options.rows);
            let mut current = self.last;
            loop {
                let Some(id) = current else {
                    return Err(BuilderError::InsufficientRows);
                };
                let rows = self.pool.node(id).rows();
                if rem <= rows {
                    break Pin::at(id, 0, (rows - rem) as CellCountInt);
                }
                rem -= rows;
                current = self.pool.node(id).prev;
            }
        };

        let viewport_pin = self.pool.alloc_pin(active_top);
        let mut tracked_pins = Vec::with_capacity(PIN_PREHEAT);
        tracked_pins.push(viewport_pin);

        let mut limits = Limits::init(self.options.cols, self.options.rows);
        limits.set(LimitKey::Bytes, self.options.max_size);
        limits.set(LimitKey::Lines, self.options.max_lines);

        // Move the pool into the result. The builder no longer owns anything.
        let pool = std::mem::take(&mut self.pool);
        self.finished = true;

        Ok(PageList {
            pool,
            first: self.first,
            last: self.last,
            page_serial: self.page_serial,
            page_serial_epoch: 0,
            page_size: self.page_size,
            page_compression: IncrementalCompressionState::default(),
            compression_overscan: (0, 0),
            recycle_node: None,
            grow_hints: [None; GROW_HINT_PAGES],
            grow_hint_next: 0,
            limits,
            total_rows,
            tracked_pins,
            viewport: Viewport::Active,
            viewport_pin,
            viewport_pin_row_offset: None,
            cols: self.options.cols,
            rows: self.options.rows,
            pause_integrity_checks: 0,
            deinited: false,
        })
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        self.deinit();
    }
}

/// Builder finish errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuilderError {
    /// Out of memory.
    OutOfMemory,
    /// The requested dimensions are invalid.
    InvalidDimensions,
    /// A page has zero rows or columns.
    InvalidPageDimensions,
    /// The builder has no pages.
    NoPages,
    /// The pages do not contain enough rows for the active area.
    InsufficientRows,
}

impl From<PageError> for BuilderError {
    fn from(value: PageError) -> Self {
        match value {
            PageError::OutOfMemory => Self::OutOfMemory,
            PageError::OutOfSize | PageError::OutOfSpace => Self::OutOfMemory,
        }
    }
}

impl PageList {
    /// Split the given node at a pin, moving the row and following rows into
    /// a new page.
    pub fn split(&mut self, pin: Pin) -> Result<(), SplitError> {
        let original_node = pin.node;
        let page_rows = self.node_rows(original_node);
        if page_rows <= 1 {
            return Err(SplitError::OutOfSpace);
        }
        if pin.y == 0 {
            return Ok(());
        }

        let cap = self.node_capacity(original_node);
        let (target, item_size) =
            create_page_ext(&mut self.pool, cap, false, &mut self.page_serial)
                .map_err(|_| SplitError::OutOfMemory)?;
        self.page_size += item_size;

        let y_start = usize::from(pin.y);
        let y_end = page_rows;
        {
            let (src, target_page) = self.pages_mut(original_node, target);
            target_page.size.rows = (y_end - y_start) as CellCountInt;
            target_page
                .clone_from(src, y_start, y_end)
                .map_err(|_| SplitError::OutOfSpace)?;
        }

        self.invalidate_node_layout(original_node);
        self.page_compression.mark_activity();

        for id in self.tracked_pins.clone() {
            let p = self.pin_mut(id);
            if p.node == original_node && p.y >= pin.y {
                p.node = target;
                p.y -= pin.y;
            }
        }

        {
            let page = self.page(original_node);
            for y in y_start..y_end {
                let row = page.get_row(y);
                unsafe { page.reset_row(row) };
            }
            page.size.rows -= (y_end - y_start) as CellCountInt;
        }

        self.link_insert_after(original_node, target);
        self.assert_integrity();
        Ok(())
    }

    /// Compact a page to the minimum memory needed by its contents.
    pub fn compact(&mut self, node: NodeId) -> Result<Option<NodeId>, PageError> {
        let page_rows = self.node_rows(node);
        assert!(page_rows > 0);

        let (req_cap, old_size) = {
            let owned = self.node(node).owned;
            let page = self.page(node);
            let req_cap = unsafe { page.exact_row_capacity(0, page_rows) };
            let old_size = match owned {
                Owned::Pool => std_size(),
                Owned::Heap => Page::layout(page.capacity).total_size,
            };
            (req_cap, old_size)
        };
        let new_size = Page::layout(req_cap).total_size;
        if new_size >= old_size {
            return Ok(None);
        }

        let (new_node, _) = create_page_ext(&mut self.pool, req_cap, true, &mut self.page_serial)?;
        self.page_size += new_size;

        {
            let (src, dst) = self.pages_mut(node, new_node);
            dst.size = src.size;
            dst.dirty = src.dirty;
            dst.clone_from(src, 0, page_rows)
                .map_err(|_| PageError::OutOfSpace)?;
        }

        for id in self.tracked_pins.clone() {
            let pin = self.pin_mut(id);
            if pin.node == node {
                pin.node = new_node;
            }
        }

        self.link_insert_before(node, new_node);
        self.unlink(node);
        self.destroy_node(node);
        self.page_compression.mark_activity();
        Ok(Some(new_node))
    }
}

/// Failure to split a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitError {
    /// Allocation failure.
    OutOfMemory,
    /// The page cannot be split further.
    OutOfSpace,
}

impl PageList {
    /// Change the maximum page bytes at runtime.
    pub fn set_max_bytes(&mut self, max: Option<usize>) {
        self.limits.set(LimitKey::Bytes, max);
        let limits = self.limits;
        limits.enforce(self, LimitKey::Bytes, DestroyMode::Reclaim);
        if self.limits.bytes.explicit == 0 {
            self.viewport = Viewport::Active;
        }
        self.assert_integrity();
    }

    /// Change the maximum scrollback rows at runtime.
    pub fn set_max_lines(&mut self, max: Option<usize>) {
        self.limits.set(LimitKey::Lines, max);
        let limits = self.limits;
        limits.enforce(self, LimitKey::Lines, DestroyMode::Reclaim);
        self.assert_integrity();
    }
}

#[cfg(test)]
mod stage1_tests {
    use super::*;

    fn set_cell(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let cell = page
                .get_row(usize::from(pin.y))
                .as_mut()
                .unwrap()
                .cells()
                .ptr(page.memory)
                .add(usize::from(pin.x));
            *cell = PageCell::init(cp);
        }
    }

    fn cell_cp(list: &mut PageList, pin: Pin) -> u32 {
        let page = list.page(pin.node);
        unsafe {
            let cell = page
                .get_row(usize::from(pin.y))
                .as_mut()
                .unwrap()
                .cells()
                .ptr(page.memory)
                .add(usize::from(pin.x));
            (*cell).codepoint()
        }
    }

    fn point(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    #[test]
    fn init_has_active_area() {
        let mut s = init(80, 24);
        assert_eq!(s.viewport(), Viewport::Active);
        let first = s.first().unwrap();
        assert_eq!(s.total_rows(), 24);
        assert_eq!(s.total_rows, 24);
        assert_eq!(s.pin_get(s.viewport_pin()).node, first);
        assert_eq!(s.get_top_left(Tag::Active), Pin::at(first, 0, 0));
        assert_eq!(
            s.scrollbar(),
            Scrollbar {
                total: 24,
                offset: 0,
                len: 24
            }
        );
        s.deinit();
    }

    #[test]
    fn init_rows_across_two_pages() {
        let rows = 100u16;
        let mut cap = STD_CAPACITY
            .adjust(page::Adjustment { cols: Some(50) })
            .unwrap();
        while cap.rows >= rows {
            cap = STD_CAPACITY
                .adjust(page::Adjustment {
                    cols: Some(cap.cols + 50),
                })
                .unwrap();
        }

        let mut s = init(cap.cols, rows);
        assert_eq!(s.viewport(), Viewport::Active);
        assert!(s.first().is_some());
        assert_eq!(s.total_rows(), usize::from(rows));
        assert_eq!(s.total_rows, usize::from(rows));
        assert_eq!(
            s.scrollbar(),
            Scrollbar {
                total: usize::from(rows),
                offset: 0,
                len: usize::from(rows)
            }
        );
        assert!(s.total_pages() >= 2);
        s.deinit();
    }

    #[test]
    #[ignore = "release page recycling benchmark"]
    fn benchmark_page_recycling() {
        use std::time::Instant;

        // Test builds simulate discard with a zero fill, so this measures
        // recycling work, not OS decommit/recommit latency.
        let mut list = init(80, 24);
        let cap = initial_capacity(80);
        for mode in [DestroyMode::Retain, DestroyMode::Reclaim] {
            let mut samples = Vec::new();
            for _ in 0..11 {
                let start = Instant::now();
                for _ in 0..1000 {
                    let id = list.create_page_node(cap).unwrap();
                    let page = list.page(id);
                    page.size.rows = 1;
                    // Dirty one cell and make the initialized layout observable.
                    unsafe { (*page.get_row_and_cell(0, 0).cell).set_codepoint(65) };
                    std::hint::black_box(page);
                    list.destroy_node_ext(id, mode, true);
                }
                samples.push(start.elapsed() / 1000);
            }
            samples.sort_unstable();
            eprintln!(
                "{mode:?} bytes={} median={:?}",
                Page::layout(cap).total_size,
                samples[5]
            );
        }
    }

    #[test]
    fn pooled_backing_matches_fresh_pages_across_layout_changes() {
        let mut list = init(80, 24);
        let mut preheated = MemoryPool::init(1).unwrap();
        list.pool.pages.append(&mut preheated.pages);
        let backing = list.pool.pages[0].memory.as_ptr();
        let small = Capacity {
            rows: 8,
            ..STD_CAPACITY
        };

        for (cap, mode, compress) in [
            (STD_CAPACITY, DestroyMode::Retain, false),
            (small, DestroyMode::Reclaim, false),
            (STD_CAPACITY, DestroyMode::Reclaim, true),
            (small, DestroyMode::Retain, true),
            (STD_CAPACITY, DestroyMode::Release, false),
        ] {
            let id = list.create_page_node(cap).unwrap();
            let page = list.page(id);
            assert_eq!(page.memory, backing);
            let fresh = Page::init(cap).unwrap();
            let len = Page::layout(cap).total_size;
            // SAFETY: both allocations have this layout and are initialized.
            unsafe {
                assert!(
                    std::slice::from_raw_parts(page.memory, len)
                        == std::slice::from_raw_parts(fresh.memory, len)
                );
                // Dirty even the padding. Retirement uses only page metadata.
                page.memory.write_bytes(0x5a, len);
            }
            if compress {
                assert!(list.compress_page(id));
            }
            list.destroy_node_ext(id, mode, true);
        }
    }

    #[test]
    fn pool_preheat_and_reset() {
        let mut pool = MemoryPool::init(PAGE_PREHEAT).unwrap();
        assert_eq!(pool.free_page_count(), PAGE_PREHEAT);
        pool.reset(ResetMode::RetainWithLimit(0));
        assert_eq!(pool.free_page_count(), 0);
        pool.deinit();
    }

    #[test]
    fn initial_capacity_falls_back_for_wide_pages() {
        let cap = initial_capacity(u16::MAX);
        assert_eq!(cap.cols, u16::MAX);
        assert!(Page::layout(cap).total_size > std_size());
    }

    #[test]
    fn point_from_pin_active_no_history() {
        let mut s = init(80, 24);
        let pin = s.pin(point(0, 0)).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, pin), Some(point(0, 0)));
        assert_eq!(
            s.point_from_pin(Tag::Screen, pin),
            Some(Point::Screen(Coordinate { x: 0, y: 0 }))
        );
        s.deinit();
    }

    #[test]
    fn point_from_pin_active_with_history() {
        let mut s = init(80, 5);
        s.grow_rows(10).unwrap();
        assert_eq!(s.total_rows, 15);

        let pin = s.pin(point(0, 0)).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, pin), Some(point(0, 0)));
        assert_eq!(
            s.point_from_pin(Tag::Screen, pin),
            Some(Point::Screen(Coordinate { x: 0, y: 10 }))
        );

        let active_top = s.get_top_left(Tag::Active);
        assert_eq!(active_top.y, 10);

        let active_pin = s.pin(Point::Screen(Coordinate { x: 0, y: 10 })).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, active_pin), Some(point(0, 0)));
        assert_eq!(
            s.point_from_pin(Tag::Screen, active_pin),
            Some(Point::Screen(Coordinate { x: 0, y: 10 }))
        );
        s.deinit();
    }

    #[test]
    fn grow_fit_in_capacity() {
        let mut s = init(80, 24);
        let first = s.first().unwrap();
        assert_eq!(s.node_rows(first), 24);
        let new = s.grow().unwrap();
        assert!(new.is_none());
        assert_eq!(s.node_rows(first), 25);
        assert_eq!(s.total_rows, 25);
        s.deinit();
    }

    #[test]
    fn grow_allocate() {
        let mut s = init(80, 24);
        // Fill the single standard page without allocating a successor.
        let first = s.first().unwrap();
        while s.node_rows(first) < usize::from(s.node_capacity(first).rows) {
            s.grow().unwrap();
        }
        assert_eq!(s.total_pages(), 1);

        let new = s.grow().unwrap().unwrap();
        assert_eq!(s.total_pages(), 2);
        assert_eq!(s.last(), Some(new));
        assert_eq!(s.node_rows(new), 1);
        s.deinit();
    }

    #[test]
    fn scroll_top_and_active() {
        let mut s = init(80, 3);
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::Top);
        assert_eq!(s.viewport(), Viewport::Top);
        assert_eq!(s.scrollbar().offset, 0);
        s.scroll(Scroll::Active);
        assert_eq!(s.viewport(), Viewport::Active);
        assert_eq!(s.scrollbar().offset, s.total_rows - 3);
        s.deinit();
    }

    #[test]
    fn scroll_delta_row() {
        let mut s = init(80, 3);
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::DeltaRow(-1));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, s.total_rows - 4);
        s.scroll(Scroll::DeltaRow(1));
        assert_eq!(s.viewport(), Viewport::Active);

        s.scroll(Scroll::DeltaRow(1));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn pin_wrap_and_bounds() {
        let mut s = init(10, 3);
        let start = s.pin(point(5, 0)).unwrap();
        let wrapped = s.pin_right_wrap(start, 14).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, wrapped), Some(point(9, 1)));

        let start = s.pin(point(5, 2)).unwrap();
        let wrapped = s.pin_left_wrap(start, 15).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, wrapped), Some(point(0, 1)));

        assert!(s.pin(point(10, 0)).is_none());
        s.deinit();
    }

    #[test]
    fn page_iterator_single_page() {
        let mut s = init(80, 24);
        let mut it = s.page_iterator(
            Direction::RightDown,
            Point::Screen(Coordinate::default()),
            None,
        );
        let chunk = it.next(&s).unwrap();
        assert_eq!(chunk.start, 0);
        assert_eq!(chunk.end, 24);
        assert!(chunk.full_page(&s));
        assert!(it.next(&s).is_none());
        s.deinit();
    }

    #[test]
    fn page_iterator_two_pages() {
        let mut s = init(80, 24);
        let first = s.first().unwrap();
        while s.node_rows(first) < usize::from(s.node_capacity(first).rows) {
            s.grow().unwrap();
        }
        s.grow_rows(5).unwrap();
        assert_eq!(s.total_pages(), 2);

        let mut it = s.page_iterator(
            Direction::RightDown,
            Point::Screen(Coordinate::default()),
            None,
        );
        let first_chunk = it.next(&s).unwrap();
        assert_eq!(first_chunk.node, first);
        assert!(first_chunk.full_page(&s));
        let second = it.next(&s).unwrap();
        assert_eq!(second.start, 0);
        assert_eq!(second.end, 5);
        assert!(it.next(&s).is_none());
        s.deinit();
    }

    #[test]
    fn row_iterator_right_down() {
        let mut s = init(10, 4);
        let pin = s.pin(point(0, 0)).unwrap();
        set_cell(&mut s, pin, 'A' as u32);
        let mut it = s.row_iterator(
            Direction::RightDown,
            Point::Active(Coordinate::default()),
            None,
        );
        let row0 = it.next(&s).unwrap();
        assert_eq!(row0.y, 0);
        assert_eq!(cell_cp(&mut s, Pin::at(row0.node, 0, 0)), 'A' as u32);
        let rows: Vec<_> = std::iter::from_fn(|| it.next(&s)).collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.last().unwrap().y, 3);
        s.deinit();
    }

    #[test]
    fn cell_iterator_right_down_and_reverse() {
        let mut s = init(4, 2);
        let mut it = s.cell_iterator(
            Direction::RightDown,
            Point::Active(Coordinate::default()),
            None,
        );
        let cells: Vec<_> = std::iter::from_fn(|| it.next(&s)).collect();
        assert_eq!(cells.len(), 8);
        assert_eq!(cells[0].x, 0);
        assert_eq!(cells[4].x, 0);
        assert_eq!(cells[4].y, 1);

        let mut it = s.cell_iterator(
            Direction::LeftUp,
            Point::Active(Coordinate::default()),
            None,
        );
        let rev: Vec<_> = std::iter::from_fn(|| it.next(&s)).collect();
        assert_eq!(rev.len(), 8);
        assert_eq!((rev[0].x, rev[0].y), (3, 1));
        s.deinit();
    }

    #[test]
    fn prompt_iterator_finds_prompts() {
        let mut s = init(10, 5);
        let p0 = s.pin(point(0, 0)).unwrap();
        let p2 = s.pin(point(0, 2)).unwrap();
        let p4 = s.pin(point(0, 4)).unwrap();
        for p in [p0, p2, p4] {
            let page = s.page(p.node);
            unsafe {
                (*page.get_row(usize::from(p.y))).set_semantic_prompt(page::SemanticPrompt::Prompt)
            };
        }

        let mut it = s.pin_prompt_iterator(p0, Direction::RightDown, None);
        assert_eq!(it.next(&s), Some(p0));
        assert_eq!(it.next(&s), Some(p2));
        assert_eq!(it.next(&s), Some(p4));
        assert_eq!(it.next(&s), None);

        let mut it = s.pin_prompt_iterator(p4, Direction::LeftUp, None);
        assert_eq!(it.next(&s), Some(p4));
        assert_eq!(it.next(&s), Some(p2));
        assert_eq!(it.next(&s), Some(p0));
        assert_eq!(it.next(&s), None);
        s.deinit();
    }

    #[test]
    fn prompt_iterator_reads_compressed_history_without_restoring_it() {
        let mut list = init(20, 3);
        list.grow_rows(6000).unwrap();
        let first = list.get_top_left(Tag::Screen);
        let prompt = list.pin_down(first, 1).unwrap();
        let continuation = list.pin_down(prompt, 1).unwrap();
        for (pin, kind) in [
            (prompt, page::SemanticPrompt::Prompt),
            (continuation, page::SemanticPrompt::PromptContinuation),
        ] {
            unsafe {
                (*list.page(pin.node).get_row(usize::from(pin.y))).set_semantic_prompt(kind);
            }
        }
        list.compress(CompressionMode::Full);
        assert!(list.node(first.node).is_compressed());
        let mut forward = list.pin_prompt_iterator(first, Direction::RightDown, None);
        let mut backward = list.pin_prompt_iterator(continuation, Direction::LeftUp, None);
        assert_eq!(forward.next(&list), Some(prompt));
        assert_eq!(backward.next(&list), Some(prompt));
        assert!(list.node(first.node).is_compressed());
    }

    #[test]
    fn erase_row_shifts_rows() {
        let mut s = init(10, 5);
        for y in 0..5 {
            let pin = s.pin(point(0, y)).unwrap();
            set_cell(&mut s, pin, ('A' as u32) + y);
        }
        s.erase_row(point(0, 1)).unwrap();
        for y in 0..4 {
            let expected = if y == 0 {
                'A' as u32
            } else {
                ('A' as u32) + y + 1
            };
            let pin = s.pin(point(0, y)).unwrap();
            assert_eq!(cell_cp(&mut s, pin), expected);
        }
        s.deinit();
    }

    #[test]
    fn erase_active_regrows() {
        let mut s = init(10, 5);
        s.erase_active(1);
        assert_eq!(s.total_rows, 5);
        assert_eq!(s.total_rows(), 5);
        s.deinit();
    }

    #[test]
    fn resize_enforces_history_bytes_before_more_output() {
        for reflow in [true, false] {
            let limit = std_size() * 2;
            let mut s = init(80, 24);
            s.set_max_bytes(Some(limit));
            s.grow_rows(989).unwrap();
            s.scroll(Scroll::Row(2));
            s.resize(Resize {
                cols: Some(400),
                reflow,
                ..Resize::default()
            })
            .unwrap();
            assert!(s.page_size() <= limit, "reflow={reflow}: {}", s.page_size());
            assert!(s.total_rows() >= 24);
            s.verify_integrity().unwrap();
        }
    }

    #[test]
    fn set_max_bytes_prunes_and_raises() {
        let mut s = init(80, 4);
        s.grow_rows(2000).unwrap();
        let before = s.total_rows;
        assert!(before > 4);
        assert!(s.total_pages() > 2);
        s.set_max_bytes(Some(std_size() * 2));
        assert!(s.total_rows < before);
        let limited = s.total_rows;

        s.set_max_bytes(Some(std_size() * 10));
        assert_eq!(s.total_rows, limited, "raising does not restore history");
        s.set_max_bytes(None);
        s.deinit();
    }

    #[test]
    fn split_moves_rows_and_pins() {
        let mut s = init(10, 5);
        let node = s.first().unwrap();
        let pin = s.pin(point(0, 3)).unwrap();
        let tracked = s.track_pin(pin);
        s.split(pin).unwrap();
        assert_eq!(s.total_pages(), 2);
        assert_eq!(s.node_rows(node), 3);
        let target = s.next_node(node).unwrap();
        assert_eq!(s.node_rows(target), 2);
        assert_eq!(s.pin_get(tracked).node, target);
        assert_eq!(s.pin_get(tracked).y, 0);
        s.deinit();
    }

    #[test]
    fn split_at_row_zero_is_noop() {
        let mut s = init(10, 5);
        let pin = s.pin(point(0, 0)).unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.total_pages(), 1);
        s.deinit();
    }

    #[test]
    fn compact_pool_page() {
        let mut s = init(10, 5);
        let node = s.first().unwrap();
        let old_size = std_size();
        let new = s.compact(node).unwrap();
        if let Some(new) = new {
            assert_eq!(s.node(new).owned, Owned::Heap);
            assert!(Page::layout(s.node_capacity(new)).total_size < old_size);
        }
        s.deinit();
    }

    #[test]
    fn memory_stats_and_usage() {
        let mut s = init(80, 24);
        let stats = s.memory_stats();
        assert_eq!(stats.resident_pages, 1);
        assert_eq!(stats.compressed_pages, 0);
        assert_eq!(stats.raw_bytes, stats.resident_raw_bytes);
        let usage = s.memory_usage();
        assert_eq!(usage.pages, 1);
        assert!(usage.virtual_bytes >= usage.resident_bytes);
        s.deinit();
    }

    #[test]
    fn clear_dirty_and_is_dirty() {
        let mut s = init(10, 3);
        let pt = point(1, 1);
        s.mark_dirty(pt);
        assert!(s.is_dirty(pt));
        s.clear_dirty();
        assert!(!s.is_dirty(pt));
        s.deinit();
    }

    #[test]
    fn builder_transfers_mixed_width_pages() {
        let mut builder = Builder::init(Options::new(4, 3)).unwrap();
        let first = builder
            .allocate_page(Capacity {
                cols: 2,
                rows: 2,
                ..STD_CAPACITY
            })
            .unwrap();
        {
            let page = builder.page(first);
            page.size.rows = 2;
            let rac = page.get_row_and_cell(0, 0);
            unsafe { (*rac.cell) = PageCell::init('A' as u32) };
        }

        let second = builder
            .allocate_page(Capacity {
                cols: 4,
                rows: 2,
                ..STD_CAPACITY
            })
            .unwrap();
        {
            let page = builder.page(second);
            page.size.rows = 2;
            let rac = page.get_row_and_cell(2, 1);
            unsafe { (*rac.cell) = PageCell::init('B' as u32) };
        }

        let mut s = builder.finish().unwrap();
        assert_eq!(s.total_rows, 4);
        assert_eq!(s.get_top_left(Tag::Active).node, first);
        assert_eq!(s.get_top_left(Tag::Active).y, 1);
        let first_pt = s.pin(Point::Screen(Coordinate { x: 0, y: 0 })).unwrap();
        assert_eq!(cell_cp(&mut s, first_pt), 'A' as u32);
        let second_pt = s.pin(Point::Screen(Coordinate { x: 2, y: 3 })).unwrap();
        assert_eq!(cell_cp(&mut s, second_pt), 'B' as u32);
        s.deinit();
    }

    #[test]
    fn builder_validation() {
        let mut builder = Builder::init(Options::new(4, 3)).unwrap();
        assert_eq!(builder.finish().unwrap_err(), BuilderError::NoPages);
        builder.deinit();

        let mut builder = Builder::init(Options::new(0, 3)).unwrap();
        assert_eq!(
            builder.finish().unwrap_err(),
            BuilderError::InvalidDimensions
        );
        builder.deinit();

        let mut builder = Builder::init(Options::new(4, 10)).unwrap();
        let page = builder
            .allocate_page(Capacity {
                cols: 4,
                rows: 2,
                ..STD_CAPACITY
            })
            .unwrap();
        builder.page(page).size.rows = 2;
        assert_eq!(
            builder.finish().unwrap_err(),
            BuilderError::InsufficientRows
        );
        builder.deinit();
    }

    #[test]
    fn page_allocation_detached_until_finalize() {
        let mut s = init(80, 3);
        let before_rows = s.total_rows;
        let before_pages = s.total_pages();
        {
            let mut allocation = s.allocate_page(initial_capacity(80)).unwrap();
            {
                let page = allocation.page();
                page.size.rows = 3;
                page.size.cols = 80;
            }

            allocation
                .finalize(AllocationLocation::Prepend, FinalizeOptions::default())
                .unwrap();
        }
        assert_eq!(s.total_rows, before_rows + 3);
        assert_eq!(s.total_pages(), before_pages + 1);
        assert_eq!(s.node_rows(s.first().unwrap()), 3);
        s.deinit();
    }

    #[test]
    fn page_allocation_deinit_leaves_list_unchanged() {
        let mut s = init(80, 3);
        let before_rows = s.total_rows;
        let before_pages = s.total_pages();
        {
            let mut allocation = s.allocate_page(initial_capacity(80)).unwrap();
            allocation.page().size.rows = 1;
            allocation.deinit();
        }
        assert_eq!(s.total_rows, before_rows);
        assert_eq!(s.total_pages(), before_pages);
        s.deinit();
    }

    #[test]
    fn clone_region_copies_content_and_remaps_pins() {
        let mut s = init(10, 4);
        for y in 0..4 {
            let pin = s.pin(point(0, y)).unwrap();
            set_cell(&mut s, pin, 'A' as u32 + y);
        }
        s.grow_rows(8).unwrap();
        for y in 0..8 {
            let pin = s.pin(Point::Screen(Coordinate { x: 0, y: 4 + y })).unwrap();
            set_cell(&mut s, pin, 'a' as u32 + y);
        }

        let pin = s.pin(Point::Screen(Coordinate { x: 1, y: 5 })).unwrap();
        let tracked = s.track_pin(pin);
        let mut remap = TrackedPinsRemap::new();
        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate::default()),
                bot: None,
                tracked_pins: Some(&mut remap),
            })
            .unwrap();

        assert_eq!(cloned.total_rows, s.total_rows);
        assert_eq!(cloned.total_pages(), s.total_pages());
        let first = cloned
            .pin(Point::Screen(Coordinate { x: 0, y: 0 }))
            .unwrap();
        assert_eq!(cell_cp(&mut cloned, first), 'A' as u32);
        let last = cloned
            .pin(Point::Screen(Coordinate {
                x: 0,
                y: (s.total_rows - 1) as u32,
            }))
            .unwrap();
        assert_eq!(cell_cp(&mut cloned, last), 'a' as u32 + 7);
        assert!(remap.contains_key(&tracked));
        let new_pin_id = remap[&tracked];
        let new_pin = cloned.pin_get(new_pin_id);
        assert_eq!(
            cloned.point_from_pin(Tag::Screen, new_pin),
            Some(Point::Screen(Coordinate { x: 1, y: 5 }))
        );
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn resize_no_reflow_rows_more_and_less() {
        let mut s = init(10, 3);
        s.resize(Resize::rows(10)).unwrap();
        assert_eq!(s.rows, 10);
        assert_eq!(s.total_rows, 10);

        s.resize(Resize::rows(2)).unwrap();
        assert_eq!(s.rows, 2);
        assert_eq!(s.total_rows, 2);
        s.deinit();
    }

    #[test]
    fn resize_no_reflow_more_rows_pulls_scrollback() {
        let mut s = init(10, 3);
        s.grow_rows(10).unwrap();
        let total = s.total_rows;
        s.resize(Resize::rows(8)).unwrap();
        assert_eq!(s.rows, 8);
        assert_eq!(s.total_rows, total);
        assert_eq!(usize::from(s.get_top_left(Tag::Active).y), total - 8);
        s.deinit();
    }

    #[test]
    fn resize_no_reflow_cols_less_and_more() {
        let mut s = init(10, 3);
        for y in 0..3 {
            let pin = s.pin(point(0, y)).unwrap();
            for x in 0..10 {
                let pin = Pin { x, ..pin };
                set_cell(&mut s, pin, ('a' as u32) + u32::from(x));
            }
        }
        s.resize(Resize::cols(5)).unwrap();
        assert_eq!(s.cols, 5);
        assert!(s.pin(point(5, 0)).is_none());
        let pin = s.pin(point(0, 0)).unwrap();
        assert_eq!(cell_cp(&mut s, pin), 'a' as u32);

        s.resize(Resize::cols(12)).unwrap();
        assert_eq!(s.cols, 12);
        for y in 0..3 {
            let pin = s.pin(point(0, y)).unwrap();
            assert_eq!(cell_cp(&mut s, pin), 'a' as u32);
            let pin = s.pin(point(4, y)).unwrap();
            assert_eq!(cell_cp(&mut s, pin), 'e' as u32);
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_column_change_basic() {
        let mut s = init(10, 3);
        let pin = s.pin(point(0, 0)).unwrap();
        for x in 0..10 {
            let pin = Pin { x, ..pin };
            set_cell(&mut s, pin, 'a' as u32 + u32::from(x));
        }
        s.resize(Resize {
            cols: Some(5),
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 5);
        let pin = s.pin(point(0, 0)).unwrap();
        assert_eq!(cell_cp(&mut s, pin), 'a' as u32);
        let pin = s.pin(point(4, 0)).unwrap();
        assert_eq!(cell_cp(&mut s, pin), 'e' as u32);
        s.deinit();
    }

    #[test]
    fn reset_moves_tracked_pins_and_invalidates_serials() {
        let mut s = init(10, 3);
        s.grow_rows(100).unwrap();
        let old_first = s.first().unwrap();
        let old_serial = s.node(old_first).serial;
        let pin = s.pin(point(0, 1)).unwrap();
        let tracked = s.track_pin(pin);

        s.reset();
        assert_eq!(s.total_rows, 3);
        let first = s.first().unwrap();
        let tracked_pin = s.pin_get(tracked);
        assert_eq!(tracked_pin.node, first);
        assert!(tracked_pin.garbage);
        assert!(!s.pin_get(s.viewport_pin()).garbage);
        assert!(!s.node_is_valid(old_first, old_serial));
        assert_eq!(s.count_tracked_pins(), 2);
        s.deinit();
    }

    #[test]
    fn compression_round_trip_and_stats() {
        let mut s = init(20, 3);
        s.grow_rows(6000).unwrap();
        assert!(s.total_pages() > 2);

        // Put content in the first cold page so restoration is observable.
        let first = s.first().unwrap();
        let pin = s.pin(Point::Screen(Coordinate { x: 2, y: 3 })).unwrap();
        assert_eq!(pin.node, first);
        let page = s.page(first);
        unsafe {
            let rac = page.get_row_and_cell(2, 3);
            *rac.cell = PageCell::init('Z' as u32);
        }
        s.clear_dirty();

        let result = s.compress(CompressionMode::Full);
        assert_eq!(result, IncrementalCompressionResult::Complete);
        let stats = s.memory_stats();
        assert!(stats.compressed_pages > 0);
        assert!(stats.encoded_bytes > 0);
        assert!(stats.estimated_savings() > 0);

        assert_eq!(s.node(first).storage(), Storage::Compressed);
        let cell = s
            .get_cell(Point::Screen(Coordinate { x: 2, y: 3 }))
            .unwrap();
        assert_eq!(unsafe { (*cell.cell).codepoint() }, 'Z' as u32);
        assert_eq!(s.node(first).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn compression_skips_visible_and_active_pages() {
        let mut s = init(20, 3);
        s.grow_rows(6000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        let active = s.get_top_left(Tag::Active).node;
        assert_eq!(s.node(active).storage(), Storage::Resident);
        let viewport = s.get_top_left(Tag::Viewport).node;
        assert_eq!(s.node(viewport).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn output_compression_only_attempts_newly_cold_pages_at_the_live_viewport() {
        let mut list = init(20, 3);
        list.grow_rows(6000).unwrap();
        let active = list.get_top_left(Tag::Active).node;
        let cold = list.node(active).prev.unwrap();
        let mut attempted = None;

        list.scroll(Scroll::Top);
        list.compress_newly_cold(&mut attempted);
        assert!(attempted.is_none());
        assert!(!list.node(cold).is_compressed());

        list.scroll(Scroll::Active);
        list.compress_newly_cold(&mut attempted);
        assert_eq!(attempted, Some(list.node(cold).serial));
        assert!(list.node(cold).is_compressed());
        assert!(!list.node(active).is_compressed());

        let _ = list.page(cold);
        list.compress_newly_cold(&mut attempted);
        assert!(!list.node(cold).is_compressed());
    }

    #[test]
    fn tracked_pin_count_and_untrack() {
        let mut s = init(10, 3);
        assert_eq!(s.count_tracked_pins(), 1);
        let pin = s.pin(point(0, 0)).unwrap();
        let tracked = s.track_pin(pin);
        assert_eq!(s.count_tracked_pins(), 2);
        s.untrack_pin(tracked);
        assert_eq!(s.count_tracked_pins(), 1);
        s.deinit();
    }

    #[test]
    fn erase_history_marks_pins_garbage() {
        let mut s = init(10, 3);
        s.grow_rows(10).unwrap();
        let pin = s.pin(Point::Screen(Coordinate { x: 0, y: 0 })).unwrap();
        let tracked = s.track_pin(pin);
        s.erase_history(None);
        assert!(s.pin_get(tracked).garbage);
        assert_eq!(s.total_rows, 3);
        s.deinit();
    }
}

#[cfg(test)]
mod stage2_tests {
    use super::*;

    fn set_cell(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let cell = page
                .get_row(usize::from(pin.y))
                .as_mut()
                .unwrap()
                .cells()
                .ptr(page.memory)
                .add(usize::from(pin.x));
            *cell = PageCell::init(cp);
        }
    }

    fn cell_cp(list: &mut PageList, pin: Pin) -> u32 {
        let page = list.page(pin.node);
        unsafe {
            let cell = page
                .get_row(usize::from(pin.y))
                .as_mut()
                .unwrap()
                .cells()
                .ptr(page.memory)
                .add(usize::from(pin.x));
            (*cell).codepoint()
        }
    }

    fn point(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn multi_page(
        cols: CellCountInt,
        page_rows: CellCountInt,
        pages: usize,
        viewport_rows: CellCountInt,
    ) -> PageList {
        let mut builder = Builder::init(Options::new(cols, viewport_rows)).unwrap();
        for p in 0..pages {
            let page_id = builder
                .allocate_page(Capacity {
                    cols,
                    rows: page_rows,
                    ..STD_CAPACITY
                })
                .unwrap();
            let page = builder.page(page_id);
            page.size.rows = page_rows;
            for y in 0..page_rows {
                let rac = page.get_row_and_cell(0, usize::from(y));
                unsafe {
                    *rac.cell = PageCell::init(
                        ('A' as u32) + (p as u32) * u32::from(page_rows) + u32::from(y),
                    )
                };
            }
        }
        builder.finish().unwrap()
    }

    #[test]
    fn erase_row_bounded_single_page() {
        let mut s = init(10, 8);
        for y in 0..8 {
            let pin = s.pin(point(0, y)).unwrap();
            set_cell(&mut s, pin, 'A' as u32 + y);
        }

        s.erase_row_bounded(point(0, 2), 3).unwrap();
        let expected = ['A', 'B', 'D', 'E', 'F', '\0', 'G', 'H'];
        for (y, want) in expected.iter().enumerate() {
            let pin = s.pin(point(0, y as u32)).unwrap();
            assert_eq!(cell_cp(&mut s, pin), *want as u32, "row {y}");
        }
        s.deinit();
    }

    #[test]
    fn erase_row_bounded_across_pages() {
        let mut s = multi_page(4, 4, 3, 4);
        assert_eq!(s.total_pages(), 3);
        assert_eq!(s.total_rows, 12);

        // Erase the second row of the first page, shifting five rows.
        s.erase_row_bounded(Point::Screen(Coordinate { x: 0, y: 1 }), 5)
            .unwrap();

        let expected = ['A', 'C', 'D', 'E', 'F', 'G', '\0', 'H', 'I', 'J', 'K', 'L'];
        for (y, want) in expected.iter().enumerate() {
            if *want == '\0' {
                continue;
            }
            let pin = s
                .pin(Point::Screen(Coordinate { x: 0, y: y as u32 }))
                .unwrap();
            assert_eq!(cell_cp(&mut s, pin), *want as u32, "row {y}");
        }
        s.deinit();
    }

    #[test]
    fn clone_partial_trimmed() {
        let mut s = multi_page(4, 4, 3, 4);
        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate { x: 0, y: 2 }),
                bot: Some(Point::Screen(Coordinate { x: 0, y: 7 })),
                tracked_pins: None,
            })
            .unwrap();

        assert_eq!(cloned.total_rows, 6);
        assert_eq!(cloned.total_rows(), 6);
        let pin = cloned
            .pin(Point::Screen(Coordinate { x: 0, y: 0 }))
            .unwrap();
        assert_eq!(cell_cp(&mut cloned, pin), 'C' as u32);
        let pin = cloned
            .pin(Point::Screen(Coordinate { x: 0, y: 5 }))
            .unwrap();
        assert_eq!(cell_cp(&mut cloned, pin), 'H' as u32);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn increase_capacity_styles_and_pins() {
        let mut s = init(10, 3);
        let node = s.first().unwrap();
        let tracked = s.track_pin(s.pin(point(1, 1)).unwrap());
        let old_cap = s.node_capacity(node);

        let new_node = s
            .increase_capacity(node, Some(IncreaseCapacity::Styles))
            .unwrap();
        assert_ne!(new_node, node);
        assert!(s.node_capacity(new_node).styles > old_cap.styles);
        assert_eq!(s.pin_get(tracked).node, new_node);
        assert_eq!(s.node_rows(new_node), 3);
        s.deinit();
    }

    #[test]
    fn split_preserves_row_metadata() {
        let mut builder = Builder::init(Options::new(6, 4)).unwrap();
        let node = builder
            .allocate_page(Capacity {
                cols: 6,
                rows: 8,
                ..STD_CAPACITY
            })
            .unwrap();
        let page = builder.page(node);
        page.size.rows = 8;
        let style = {
            let mut style = style::Style::default();
            style.set_bold(true);
            style
        };
        let style_id = unsafe { page.styles.add(page.memory, style) }.unwrap();
        let link_id = page
            .insert_hyperlink(&super::super::hyperlink::Hyperlink {
                id: super::super::hyperlink::HyperlinkId::Implicit(1),
                uri: b"https://example.com".to_vec(),
            })
            .unwrap();
        unsafe {
            let rac = page.get_row_and_cell(1, 5);
            (*rac.cell).set_codepoint('X' as u32);
            (*rac.row).set_wrap(true);
            (*rac.cell).set_style_id(style_id);
            page.set_graphemes(rac.row, rac.cell, &[0x0301]).unwrap();
            page.set_hyperlink(rac.row, rac.cell, link_id).unwrap();
        }
        let mut s = builder.finish().unwrap();
        let pin = s.pin(Point::Screen(Coordinate { x: 1, y: 5 })).unwrap();
        s.split(pin).unwrap();

        let target = s.next_node(node).unwrap();
        let page = s.page(target);
        let rac = page.get_row_and_cell(1, 0);
        assert!(unsafe { (*rac.row).wrap() });
        assert_eq!(unsafe { (*rac.cell).style_id() }, style_id);
        assert_eq!(
            unsafe { page.lookup_grapheme(rac.cell) },
            Some(&[0x0301][..])
        );
        assert!(unsafe { page.lookup_hyperlink(rac.cell) }.is_some());
        s.deinit();
    }

    #[test]
    fn resize_less_rows_trims_trailing_blanks() {
        let mut s = init(10, 5);
        let pin = s.pin(point(0, 0)).unwrap();
        set_cell(&mut s, pin, 'A' as u32);

        s.resize(Resize::rows(3)).unwrap();
        assert_eq!(s.rows, 3);
        assert_eq!(s.total_rows, 3);
        s.deinit();
    }

    #[test]
    fn resize_more_rows_extends_blanks() {
        let mut s = init(10, 3);
        s.resize(Resize::rows(6)).unwrap();
        assert_eq!(s.rows, 6);
        assert_eq!(s.total_rows, 6);
        assert_eq!(s.total_rows(), 6);
        let pin = s.pin(point(0, 5)).unwrap();
        assert_eq!(cell_cp(&mut s, pin), 0);
        s.deinit();
    }

    #[test]
    fn max_lines_enforces_at_page_boundaries() {
        let mut s = init(20, 4);
        s.grow_rows(6000).unwrap();
        let before = s.total_rows;
        let page_rows = usize::from(initial_capacity(20).rows);
        s.set_max_lines(Some(page_rows));
        assert!(s.total_rows < before);
        assert!(s.total_rows - usize::from(s.rows) <= page_rows + page_rows);
        s.deinit();
    }

    #[test]
    fn scroll_clear_pushes_rows_to_history() {
        let mut s = init(10, 4);
        let pin = s.pin(point(0, 0)).unwrap();
        set_cell(&mut s, pin, 'A' as u32);
        let before = s.total_rows;
        s.scroll_clear().unwrap();
        assert_eq!(s.total_rows, before + 1);
        s.deinit();
    }

    #[test]
    fn erasing_active_rows_preserves_shared_history_and_viewport() {
        let mut s = init(10, 5);
        s.grow_rows(5).unwrap();
        s.scroll(Scroll::Row(2));
        let history = s.pin(Point::Screen(Coordinate::new(0, 2))).unwrap();
        set_cell(&mut s, history, 65);
        assert_eq!(s.scrollbar().offset, 2);
        s.erase_row(point(0, 0)).unwrap();
        assert_eq!(s.scrollbar().offset, 2);
        s.erase_active(0);
        assert_eq!(s.scrollbar().offset, 2);
        assert_eq!(cell_cp(&mut s, history), 65);
        assert_eq!(s.total_rows(), 10);
        s.verify_integrity().unwrap();
    }

    #[test]
    fn erasing_entire_active_page_keeps_resized_width() {
        let mut s = init(10, 4);
        s.resize(Resize::cols(5)).unwrap();
        s.erase_active(3);
        assert_eq!(s.node_cols(s.first().unwrap()), 5);
    }

    #[test]
    fn clearing_dirty_bits_does_not_restore_cold_pages() {
        let mut s = init(20, 3);
        let top = Point::Screen(Coordinate::default());
        s.mark_dirty(top);
        s.grow_rows(6000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        let before = s.memory_stats();
        assert!(before.compressed_pages > 0);
        s.clear_dirty();
        let after = s.memory_stats();
        assert_eq!(before.compressed_pages, after.compressed_pages);
        assert_eq!(before.resident_pages, after.resident_pages);
        assert!(!s.is_dirty(top));
    }

    #[test]
    fn memory_stats_do_not_restore_compressed_pages() {
        let mut s = init(20, 3);
        s.grow_rows(6000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        assert_eq!(s.node(first).storage(), Storage::Compressed);

        let stats = s.memory_stats();
        assert!(stats.compressed_pages > 0);
        assert_eq!(s.node(first).storage(), Storage::Compressed);
        s.deinit();
    }

    #[test]
    fn scrollbar_zero_size_has_no_history() {
        let mut s = PageList::init(Options {
            cols: 20,
            rows: 4,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap();
        s.grow_rows(100).unwrap();
        assert_eq!(s.scrollbar().total, 4);
        assert_eq!(s.scrollbar().offset, 0);
        s.scroll(Scroll::DeltaRow(-5));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn init_page_size_accounting() {
        let mut s = init(80, 24);
        let stats = s.memory_stats();
        assert_eq!(stats.resident_pages, 1);
        assert_eq!(
            stats.raw_bytes,
            Page::layout(initial_capacity(80)).total_size
        );
        assert_eq!(s.memory_usage().virtual_bytes, std_size());
        assert_eq!(s.free_pool_pages(), 0);
        s.deinit();
    }
}

#[cfg(test)]
mod stage3_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn set_cell_cp(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            *rac.cell = PageCell::init(cp);
        }
    }

    fn fill_last_page(s: &mut PageList) {
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
    }

    #[test]
    fn scroll_to_row_and_pin() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        let total = s.total_rows;

        s.scroll(Scroll::Row(5));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, 5);

        s.scroll(Scroll::Row(midpoint(total)));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, midpoint(total));

        let pin = s.pin(Point::Screen(Coordinate { x: 0, y: 7 })).unwrap();
        s.scroll(Scroll::Pin(pin));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, 7);

        let top = s.first().unwrap();
        s.scroll(Scroll::Pin(Pin::new(top)));
        assert_eq!(s.viewport(), Viewport::Top);
        s.deinit();
    }

    fn midpoint(total: usize) -> usize {
        total / 2
    }

    #[test]
    fn scroll_to_row_clamps_to_active_and_top() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        let total = s.total_rows;

        s.scroll(Scroll::Row(0));
        assert_eq!(s.viewport(), Viewport::Top);
        s.scroll(Scroll::Row(total));
        assert_eq!(s.viewport(), Viewport::Active);
        s.scroll(Scroll::Row(total - 3));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn scroll_delta_prompt() {
        let mut s = init(10, 6);
        s.grow_rows(20).unwrap();
        let prompt_rows = [0usize, 8, 16];
        for y in prompt_rows {
            let pin = s
                .pin(Point::Screen(Coordinate { x: 0, y: y as u32 }))
                .unwrap();
            let page = s.page(pin.node);
            unsafe {
                (*page.get_row(usize::from(pin.y)))
                    .set_semantic_prompt(page::SemanticPrompt::Prompt)
            };
        }

        s.scroll(Scroll::Top);
        s.scroll(Scroll::DeltaPrompt(1));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, 8);

        s.scroll(Scroll::DeltaPrompt(1));
        assert_eq!(s.scrollbar().offset, 16);

        s.scroll(Scroll::DeltaPrompt(-1));
        assert_eq!(s.scrollbar().offset, 8);
        s.deinit();
    }

    #[test]
    fn page_iterator_count_crosses_pages() {
        let mut s = init(10, 4);
        s.grow_rows(2000).unwrap();
        let first = s.first().unwrap();
        let pin = Pin::new(first);
        let mut it = s.pin_page_iterator_count(pin, Direction::RightDown, 300);
        let mut total = 0;
        while let Some(chunk) = it.next(&s) {
            total += chunk.len();
        }
        assert_eq!(total, 300);
        s.deinit();
    }

    #[test]
    fn page_iterator_reverse_includes_row_zero() {
        let mut s = init(10, 4);
        s.grow_rows(10).unwrap();
        let pin = s.pin(Point::Screen(Coordinate { x: 0, y: 5 })).unwrap();
        let mut it = s.pin_page_iterator(pin, Direction::LeftUp, None);
        let mut rows = 0;
        while let Some(chunk) = it.next(&s) {
            rows += chunk.len();
        }
        assert_eq!(rows, 6);
        s.deinit();
    }

    #[test]
    fn grow_carries_used_style_capacity() {
        let mut s = init(10, 3);
        let node = s.first().unwrap();
        let node = s
            .increase_capacity(node, Some(IncreaseCapacity::Styles))
            .unwrap();
        let cap = s.node_capacity(node);

        // Use one style and fill the page.
        {
            let page = s.page(node);
            let style = {
                let mut style = style::Style::default();
                style.set_bold(true);
                style
            };
            let id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            let rac = page.get_row_and_cell(0, 0);
            unsafe {
                (*rac.cell).set_codepoint('A' as u32);
                (*rac.cell).set_style_id(id);
            }
        }
        fill_last_page(&mut s);
        let next = s.grow().unwrap().unwrap();
        assert!(s.node_capacity(next).styles >= cap.styles.min(1));
        s.deinit();
    }

    #[test]
    fn grow_prune_reuses_first_page() {
        let mut s = init(80, 4);
        s.grow_rows(2000).unwrap();
        let first = s.first().unwrap();
        let first_rows = s.node_rows(first);
        let total = s.total_rows;

        s.set_max_bytes(Some(std_size() * 3));
        assert!(s.total_rows < total);
        assert_ne!(s.first(), Some(first));
        assert!(s.node_rows(s.first().unwrap()) > 0);
        assert!(first_rows > 0);
        s.deinit();
    }

    #[test]
    fn erase_row_marks_page_dirty() {
        let mut s = init(10, 4);
        s.clear_dirty();
        s.erase_row(crate::terminal::point::Point::Active(
            crate::terminal::point::Coordinate { x: 0, y: 1 },
        ))
        .unwrap();
        assert!(
            s.node_mut(s.first().unwrap())
                .page_if_resident()
                .unwrap()
                .dirty
        );
        s.deinit();
    }

    #[test]
    fn erase_row_bounded_invalidates_viewport_cache() {
        let mut s = init(10, 4);
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::Row(3));
        let before = s.scrollbar().offset;
        s.erase_row_bounded(
            crate::terminal::point::Point::Screen(crate::terminal::point::Coordinate {
                x: 0,
                y: 1,
            }),
            2,
        )
        .unwrap();
        assert_eq!(s.scrollbar().offset, before - 1);
        s.deinit();
    }

    #[test]
    fn clone_less_than_active_pads_blanks() {
        let mut s = init(10, 4);
        s.grow_rows(10).unwrap();
        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate { x: 0, y: 0 }),
                bot: Some(Point::Screen(Coordinate { x: 0, y: 1 })),
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(cloned.total_rows, 4);
        assert_eq!(cloned.total_rows(), 4);
        assert!(cloned.first().is_some());
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn split_last_page_makes_new_page_last() {
        let mut s = init(10, 6);
        let node = s.first().unwrap();
        let pin = s
            .pin(crate::terminal::point::Point::Active(
                crate::terminal::point::Coordinate { x: 0, y: 4 },
            ))
            .unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.last(), s.next_node(node));
        assert_eq!(s.node_rows(node), 4);
        assert_eq!(s.node_rows(s.last().unwrap()), 2);
        s.deinit();
    }

    #[test]
    fn split_preserves_generation_of_live_page() {
        let mut s = init(10, 6);
        let node = s.first().unwrap();
        let serial = s.node(node).serial;
        let pin = s
            .pin(crate::terminal::point::Point::Active(
                crate::terminal::point::Coordinate { x: 0, y: 3 },
            ))
            .unwrap();
        s.split(pin).unwrap();
        assert_ne!(s.node(node).serial, serial);
        assert!(s.node_is_valid(node, s.node(node).serial));
        assert!(!s.node_is_valid(node, serial));
        s.deinit();
    }

    #[test]
    fn increase_capacity_each_dimension() {
        let mut s = init(10, 3);
        for dim in [
            IncreaseCapacity::GraphemeBytes,
            IncreaseCapacity::HyperlinkBytes,
            IncreaseCapacity::HyperlinkCells,
            IncreaseCapacity::StringBytes,
        ] {
            let before = s.node_capacity(s.first().unwrap());
            let new = s.increase_capacity(s.first().unwrap(), Some(dim)).unwrap();
            let after = s.node_capacity(new);
            match dim {
                IncreaseCapacity::GraphemeBytes => {
                    assert!(after.grapheme_bytes > before.grapheme_bytes)
                }
                IncreaseCapacity::HyperlinkBytes => {
                    assert!(after.hyperlink_bytes > before.hyperlink_bytes)
                }
                IncreaseCapacity::HyperlinkCells => {
                    assert!(after.hyperlink_cells > before.hyperlink_cells)
                }
                IncreaseCapacity::StringBytes => {
                    assert!(after.string_bytes > before.string_bytes)
                }
                IncreaseCapacity::Styles => unreachable!(),
            }
        }
        s.deinit();
    }

    #[test]
    fn increase_capacity_from_zero_dimension() {
        let mut builder = Builder::init(Options::new(10, 3)).unwrap();
        let node = builder
            .allocate_page(Capacity {
                cols: 10,
                rows: 3,
                styles: 0,
                grapheme_bytes: 0,
                string_bytes: 0,
                hyperlink_bytes: 0,
                hyperlink_cells: 0,
            })
            .unwrap();
        builder.page(node).size.rows = 3;
        let mut s = builder.finish().unwrap();

        let new = s
            .increase_capacity(node, Some(IncreaseCapacity::Styles))
            .unwrap();
        assert_eq!(s.node_capacity(new).styles, STD_CAPACITY.styles);
        s.deinit();
    }

    #[test]
    fn compact_then_grow_allocates() {
        let mut s = init(10, 4);
        let node = s.first().unwrap();
        let compacted = s.compact(node).unwrap();
        if let Some(new) = compacted {
            assert_eq!(s.node(new).owned, Owned::Heap);
            assert_eq!(s.total_pages(), 1);
            let grown = s.grow().unwrap().unwrap();
            assert_ne!(grown, new);
            assert_eq!(s.total_pages(), 2);
        }
        s.deinit();
    }

    #[test]
    fn allocation_finalize_compresses_prepended_page() {
        let mut s = init(20, 3);
        s.grow_rows(4000).unwrap();
        let mut allocation = s.allocate_page(initial_capacity(20)).unwrap();
        {
            let page = allocation.page();
            page.size.rows = 3;
            page.size.cols = 20;
        }
        allocation
            .finalize(
                AllocationLocation::Prepend,
                FinalizeOptions { compress: true },
            )
            .unwrap();
        drop(allocation);
        let first = s.first().unwrap();
        assert_eq!(s.node(first).storage(), Storage::Compressed);
        s.deinit();
    }

    #[test]
    fn reset_discards_corrupted_compressed_data() {
        let mut s = init(20, 3);
        s.grow_rows(4000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        assert_eq!(s.node(first).storage(), Storage::Compressed);
        s.reset();
        assert_eq!(s.total_rows, 3);
        s.deinit();
    }

    #[test]
    fn deinit_discards_corrupted_compressed_data() {
        let mut s = init(20, 3);
        s.grow_rows(4000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        s.deinit();
    }

    #[test]
    fn page_allocation_rejects_limits_before_modifying() {
        let mut s = PageList::init(Options {
            cols: 10,
            rows: 3,
            max_size: None,
            max_lines: Some(0),
        })
        .unwrap();
        let before_rows = s.total_rows;
        let before_pages = s.total_pages();
        let max_lines = usize::from(initial_capacity(10).rows);
        let rows = (max_lines + 1) as CellCountInt;
        let result = {
            let mut allocation = s
                .allocate_page(Capacity {
                    cols: 10,
                    rows,
                    ..STD_CAPACITY
                })
                .unwrap();
            {
                let page = allocation.page();
                page.size.rows = rows;
                page.size.cols = 10;
            }
            allocation.finalize(AllocationLocation::Prepend, FinalizeOptions::default())
        };
        assert_eq!(result, Err(FinalizeError::MaxLinesExceeded));
        assert_eq!(s.total_rows, before_rows);
        assert_eq!(s.total_pages(), before_pages);
        s.deinit();
    }

    #[test]
    fn clone_preserves_dirty_flag() {
        let mut s = init(10, 3);
        let page = s.page(s.first().unwrap());
        page.dirty = true;
        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate::default()),
                bot: None,
                tracked_pins: None,
            })
            .unwrap();
        assert!(cloned.node(cloned.first().unwrap()).metadata().rows() > 0);
        assert!(cloned.page(cloned.first().unwrap()).dirty);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn resize_less_cols_clears_graphemes() {
        let mut s = init(10, 3);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(8, 0);
                (*rac.cell).set_codepoint('X' as u32);
                page.set_graphemes(rac.row, rac.cell, &[0x0301]).unwrap();
            }
            assert_eq!(page.grapheme_count(), 1);
        }
        s.resize(Resize::cols(5)).unwrap();
        let page = s.page(s.first().unwrap());
        assert_eq!(page.grapheme_count(), 0);
        s.deinit();
    }

    #[test]
    fn increase_capacity_preserves_dirty_flag() {
        let mut s = init(10, 3);
        s.page(s.first().unwrap()).dirty = true;
        let node = s
            .increase_capacity(s.first().unwrap(), Some(IncreaseCapacity::Styles))
            .unwrap();
        assert!(s.page(node).dirty);
        s.deinit();
    }

    #[test]
    fn grow_non_standard_pages() {
        let cols = STD_CAPACITY.max_cols().unwrap().saturating_add(1);
        let mut s = init(cols, 3);
        assert_eq!(s.node(s.first().unwrap()).owned, Owned::Heap);
        fill_last_page(&mut s);
        let next = s.grow().unwrap().unwrap();
        assert!(s.node(next).owned == Owned::Heap || s.node(next).owned == Owned::Pool);
        assert_eq!(s.node_cols(next), usize::from(cols));
        s.deinit();
    }

    #[test]
    fn clear_history_leaves_active_area() {
        let mut s = init(10, 4);
        s.grow_rows(1000).unwrap();
        let active = s.get_top_left(Tag::Active);
        s.erase_history(None);
        assert_eq!(s.total_rows, 4);
        assert_eq!(s.first(), Some(active.node));
        assert!(s.get_bottom_right(Tag::History).is_none());
        s.deinit();
    }

    #[test]
    fn preserved_page_borrows_resident() {
        let mut s = init(80, 24);
        let node = s.first().unwrap();
        {
            let page = s.page(node);
            page.dirty = true;
            let rac = page.get_row_and_cell(3, 2);
            unsafe { *rac.cell = PageCell::init('X' as u32) };
        }

        let preserved = s.page_preserving_state(node).unwrap();
        assert!(!preserved.is_owned());
        assert_eq!(preserved.node_id(), Some(node));
        let page = preserved.page(&mut s);
        assert!(page.dirty);
        let rac = page.get_row_and_cell(3, 2);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'X' as u32);
        assert_eq!(s.node(node).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn preserved_page_decodes_compressed_without_restoring() {
        let mut s = init(20, 3);
        s.grow_rows(6000).unwrap();
        let node = s.first().unwrap();
        {
            let page = s.page(node);
            page.dirty = true;
            let rac = page.get_row_and_cell(3, 2);
            unsafe { *rac.cell = PageCell::init('X' as u32) };
        }

        let _ = s.compress(CompressionMode::Full);
        assert_eq!(s.node(node).storage(), Storage::Compressed);
        let stats = s.memory_stats();

        let preserved = s.page_preserving_state(node).unwrap();
        assert!(preserved.is_owned());
        assert_eq!(preserved.node_id(), None);
        let page = preserved.page(&mut s);
        assert!(page.dirty);
        let rac = page.get_row_and_cell(3, 2);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'X' as u32);

        // The node's representation and accounting are untouched.
        assert_eq!(s.node(node).storage(), Storage::Compressed);
        assert_eq!(s.memory_stats(), stats);

        drop(preserved);
        assert_eq!(s.node(node).storage(), Storage::Compressed);

        // Normal page access still restores correctly.
        let cell = s
            .get_cell(Point::Screen(Coordinate { x: 3, y: 2 }))
            .unwrap();
        assert_eq!(unsafe { (*cell.cell).codepoint() }, 'X' as u32);
        assert_eq!(s.node(node).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn memory_usage_full_lifecycle() {
        let mut s = init(80, 24);
        let fresh = s.memory_usage();
        assert_eq!(fresh.pages, s.total_pages());
        assert_eq!(fresh.virtual_bytes, std_size());
        assert_eq!(fresh.resident_bytes, s.page_size());
        assert!(fresh.resident_bytes <= fresh.virtual_bytes);
        assert_eq!(fresh.compressed_pages, 0);
        assert_eq!(fresh.compressed_bytes, 0);

        // Create exactly two complete cold history pages.
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0usize;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= 2 {
                break;
            }
            s.grow().unwrap();
        }
        let before = s.memory_usage();
        assert_eq!(before.pages, s.total_pages());
        assert_eq!(
            before.virtual_bytes,
            s.page_size() + s.free_pool_pages() * std_size()
        );
        assert!(before.resident_bytes <= before.virtual_bytes);

        let _ = s.compress(CompressionMode::Full);
        let compressed = s.memory_usage();
        assert_eq!(compressed.pages, before.pages);
        assert_eq!(compressed.virtual_bytes, before.virtual_bytes);
        assert!(compressed.resident_bytes < before.resident_bytes);
        assert!(compressed.compressed_pages > 0);
        assert!(compressed.compressed_bytes > 0);
        assert_eq!(
            compressed.resident_bytes,
            s.memory_stats().estimated_resident_bytes()
        );

        assert_eq!(compressed, s.memory_usage());

        let first = s.first().unwrap();
        let _ = s.page(first);
        let restored = s.memory_usage();
        assert_eq!(restored.compressed_pages, compressed.compressed_pages - 1);
        assert!(restored.resident_bytes > compressed.resident_bytes);
        assert_eq!(restored.virtual_bytes, before.virtual_bytes);

        s.erase_history(None);
        let erased = s.memory_usage();
        assert!(erased.pages < restored.pages);
        assert_eq!(erased.virtual_bytes, before.virtual_bytes);
        assert!(erased.resident_bytes < restored.resident_bytes);
        s.deinit();
    }

    #[test]
    fn memory_stats_include_unused_pool_backing() {
        let mut s = init(80, 24);
        {
            let mut allocation = s
                .allocate_page(Capacity {
                    cols: 1,
                    rows: 1,
                    ..STD_CAPACITY
                })
                .unwrap();
            {
                let page = allocation.page();
                page.size.rows = 1;
                page.size.cols = 1;
            }
            allocation
                .finalize(AllocationLocation::Prepend, FinalizeOptions::default())
                .unwrap();
        }

        let stats = s.memory_stats();
        assert!(stats.raw_bytes < s.page_size());
        assert_eq!(stats.raw_bytes, stats.resident_raw_bytes);
        assert_eq!(stats.resident_backing_bytes, s.page_size());
        assert_eq!(stats.estimated_resident_bytes(), s.page_size());
        assert!(stats.estimated_savings() == 0);
        s.deinit();
    }

    #[test]
    fn resize_more_rows_with_history() {
        let mut s = init(10, 3);
        s.grow_rows(50).unwrap();
        let pt = s.get_cell(Point::Active(Coordinate::default())).unwrap();
        assert_eq!(
            pt.screen_point(&s),
            Point::Screen(Coordinate { x: 0, y: 50 })
        );

        let pin = s.pin(Point::Active(Coordinate { x: 0, y: 2 })).unwrap();
        let tracked = s.track_pin(pin);

        s.resize(Resize::rows(5)).unwrap();
        assert_eq!(s.rows, 5);
        assert_eq!(s.total_rows, 53);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(tracked)),
            Some(Point::Active(Coordinate { x: 0, y: 4 }))
        );

        let pt = s.get_cell(Point::Active(Coordinate::default())).unwrap();
        assert_eq!(
            pt.screen_point(&s),
            Point::Screen(Coordinate { x: 0, y: 48 })
        );
        s.deinit();
    }

    #[test]
    fn resize_less_rows_cursor_on_bottom() {
        let mut s = init(10, 10);
        for y in 0..10u32 {
            let pin = s.pin(Point::Active(Coordinate { x: 0, y })).unwrap();
            set_cell_cp(&mut s, pin, y);
        }
        let pin = s.pin(Point::Active(Coordinate { x: 0, y: 9 })).unwrap();
        let tracked = s.track_pin(pin);
        let before_cell = s
            .get_cell(Point::Active(Coordinate { x: 0, y: 9 }))
            .unwrap();
        assert_eq!(unsafe { (*before_cell.cell).codepoint() }, 9);

        s.resize(Resize::rows(5)).unwrap();
        assert_eq!(s.rows, 5);
        assert_eq!(s.total_rows, 10);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(tracked)),
            Some(Point::Active(Coordinate { x: 0, y: 4 }))
        );
        let pt = s.get_cell(Point::Active(Coordinate::default())).unwrap();
        assert_eq!(
            pt.screen_point(&s),
            Point::Screen(Coordinate { x: 0, y: 5 })
        );
        s.deinit();
    }

    #[test]
    fn resize_less_rows_cursor_in_scrollback() {
        let mut s = init(10, 10);
        for y in 0..10u32 {
            let pin = s.pin(Point::Active(Coordinate { x: 0, y })).unwrap();
            set_cell_cp(&mut s, pin, y);
        }
        let pin = s.pin(Point::Active(Coordinate { x: 0, y: 2 })).unwrap();
        let tracked = s.track_pin(pin);

        s.resize(Resize::rows(5)).unwrap();
        assert_eq!(s.total_rows, 10);
        assert!(s.point_from_pin(Tag::Active, s.pin_get(tracked)).is_none());
        assert_eq!(
            s.point_from_pin(Tag::Screen, s.pin_get(tracked)),
            Some(Point::Screen(Coordinate { x: 0, y: 2 }))
        );
        let pt = s.get_cell(Point::Active(Coordinate::default())).unwrap();
        assert_eq!(
            pt.screen_point(&s),
            Point::Screen(Coordinate { x: 0, y: 5 })
        );
        s.deinit();
    }

    #[test]
    fn resize_less_rows_trims_blank_lines_cursor_in_blank() {
        let mut s = init(10, 5);
        let pin = s.pin(Point::Active(Coordinate { x: 0, y: 0 })).unwrap();
        set_cell_cp(&mut s, pin, 'A' as u32);
        for y in 1..5 {
            let pin = s.pin(Point::Active(Coordinate { x: 0, y })).unwrap();
            let page = s.page(pin.node);
            unsafe {
                let rac = page.get_row_and_cell(0, usize::from(pin.y));
                (*rac.cell).set_content_rgb(page::CellRgb {
                    r: 0xFF,
                    g: 0,
                    b: 0,
                });
            }
        }

        let pin = s.pin(Point::Active(Coordinate { x: 0, y: 3 })).unwrap();
        let tracked = s.track_pin(pin);

        s.resize(Resize::rows(2)).unwrap();
        assert_eq!(s.rows, 2);
        assert_eq!(s.total_rows, 4);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(tracked)),
            Some(Point::Active(Coordinate { x: 0, y: 1 }))
        );
        s.deinit();
    }

    #[test]
    fn resize_less_rows_trims_blank_lines_erases_pages() {
        let mut s = init(100, 5);
        let page_rows = usize::from(initial_capacity(100).rows);
        s.resize(Resize::rows((page_rows + 10) as CellCountInt))
            .unwrap();
        assert_eq!(s.total_pages(), 2);

        // Write only into the first row; everything after is blank.
        let pin = s.pin(Point::Screen(Coordinate { x: 0, y: 0 })).unwrap();
        set_cell_cp(&mut s, pin, 'A' as u32);

        s.resize(Resize::rows(5)).unwrap();
        assert_eq!(s.rows, 5);
        assert_eq!(s.total_rows, 5);
        assert_eq!(s.total_pages(), 1);
        s.deinit();
    }

    #[test]
    fn resize_more_rows_contains_viewport() {
        let mut s = PageList::init(Options {
            cols: 5,
            rows: 5,
            max_size: Some(1),
            max_lines: None,
        })
        .unwrap();
        s.grow().unwrap();
        assert_eq!(s.total_rows, 6);
        s.scroll(Scroll::DeltaRow(-1));
        assert_eq!(s.viewport(), Viewport::Top);

        s.resize(Resize::rows(7)).unwrap();
        assert_eq!(s.rows, 7);
        assert_eq!(s.total_rows, 7);
        assert_eq!(s.viewport(), Viewport::Top);
        s.deinit();
    }

    #[test]
    fn resize_less_cols_pin_in_trimmed_cols() {
        let mut s = init(10, 10);
        let pin = s.pin(Point::Active(Coordinate { x: 8, y: 2 })).unwrap();
        let tracked = s.track_pin(pin);

        s.resize(Resize::cols(5)).unwrap();
        assert_eq!(s.cols, 5);
        assert_eq!(s.total_rows, 10);
        let pin = s.pin_get(tracked);
        assert_eq!(pin.x, 4);
        assert_eq!(
            s.point_from_pin(Tag::Active, pin),
            Some(Point::Active(Coordinate { x: 4, y: 2 }))
        );

        let mut it = s.row_iterator(
            Direction::RightDown,
            Point::Screen(Coordinate::default()),
            None,
        );
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            let cells = unsafe { s.page(row.node).get_cells(rac.row) };
            assert_eq!(cells.len(), 5);
        }
        s.deinit();
    }

    #[test]
    fn resize_more_cols_with_spacer_head() {
        let mut s = init(2, 3);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
            }
        }

        s.resize(Resize::cols(10)).unwrap();
        assert_eq!(s.cols, 10);
        assert_eq!(s.total_rows, 3);
        let mut it = s.row_iterator(
            Direction::RightDown,
            Point::Screen(Coordinate::default()),
            None,
        );
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            let cells = unsafe { s.page(row.node).get_cells(rac.row) };
            assert_eq!(cells.len(), 10);
        }
        s.deinit();
    }

    #[test]
    fn scroll_clear_skips_blank_rows_and_stops_at_spacer() {
        let mut s = PageList::init(Options {
            cols: 10,
            rows: 6,
            max_size: Some(1),
            max_lines: None,
        })
        .unwrap();
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                for y in 0..6 {
                    (*page.get_row(y)).set_blank(false);
                }
                *page.get_row_and_cell(0, 0).cell = PageCell::init('A' as u32);
                let rac = page.get_row_and_cell(9, 1);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
                (*rac.row).set_wrap(true);
                (*page.get_row(4)).set_blank(true);
                (*page.get_row(5)).set_blank(true);
            }
            let mut style = style::Style::default();
            style.set_bold(true);
            let style_id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            unsafe {
                let rac = page.get_row_and_cell(3, 2);
                (*rac.cell).set_style_id(style_id);
                (*rac.row).set_styled(true);
            }
        }

        let before = s.total_rows;
        s.scroll_clear().unwrap();
        assert_eq!(s.total_rows - before, 2);
        s.deinit();
    }
}

#[cfg(test)]
mod stage4_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn init_opts(opts: Options) -> PageList {
        PageList::init(opts).unwrap()
    }

    fn cell_cp(list: &mut PageList, pin: Pin) -> u32 {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            (*rac.cell).codepoint()
        }
    }

    fn set_cell_cp(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            *rac.cell = PageCell::init(cp);
        }
    }

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn screen(x: CellCountInt, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    fn multi_page(
        cols: CellCountInt,
        page_rows: CellCountInt,
        pages: usize,
        viewport_rows: CellCountInt,
    ) -> PageList {
        let mut builder = Builder::init(Options::new(cols, viewport_rows)).unwrap();
        for p in 0..pages {
            let page_id = builder
                .allocate_page(Capacity {
                    cols,
                    rows: page_rows,
                    ..STD_CAPACITY
                })
                .unwrap();
            let page = builder.page(page_id);
            page.size.rows = page_rows;
            for y in 0..page_rows {
                let rac = page.get_row_and_cell(0, usize::from(y));
                unsafe {
                    *rac.cell = PageCell::init(
                        ('A' as u32) + (p as u32) * u32::from(page_rows) + u32::from(y),
                    )
                };
            }
        }
        builder.finish().unwrap()
    }

    fn fill_last_page(s: &mut PageList) {
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
    }

    #[test]
    fn init_more_than_max_cols() {
        let cols = STD_CAPACITY.max_cols().unwrap() + 1;
        let mut s = init(cols, 24);
        assert_eq!(s.cols, cols);
        assert_eq!(s.total_rows(), 24);
        assert!(s.node(s.first().unwrap()).owned == Owned::Heap);
        s.deinit();
    }

    #[test]
    fn point_from_pin_active_from_prior_page() {
        let mut s = multi_page(4, 4, 3, 4);
        let pin = s.pin(screen(0, 0)).unwrap();
        assert!(s.point_from_pin(Tag::Active, pin).is_none());
        let pin = s.pin(screen(0, 8)).unwrap();
        assert_eq!(s.point_from_pin(Tag::Active, pin), Some(active(0, 0)));
        s.deinit();
    }

    #[test]
    fn point_from_pin_traverse_pages() {
        let mut s = multi_page(4, 4, 3, 4);
        for y in 0..12u32 {
            let pin = s.pin(screen(0, y)).unwrap();
            assert_eq!(s.point_from_pin(Tag::Screen, pin), Some(screen(0, y)));
        }
        let pin = s.pin(screen(0, 12));
        assert!(pin.is_none());
        s.deinit();
    }

    #[test]
    fn active_after_grow() {
        let mut s = init(10, 3);
        let first = s.first().unwrap();
        s.grow().unwrap();
        assert_eq!(s.get_top_left(Tag::Active).node, first);
        assert_eq!(s.get_top_left(Tag::Active).y, 1);
        s.grow().unwrap();
        assert_eq!(s.get_top_left(Tag::Active).y, 2);
        s.deinit();
    }

    #[test]
    fn grow_allows_exceeding_max_size_for_active_area() {
        let mut s = init_opts(Options {
            cols: 10,
            rows: 3,
            max_size: Some(0),
            max_lines: None,
        });
        for _ in 0..100 {
            s.grow().unwrap();
        }
        assert!(s.total_rows >= 3);
        assert_eq!(s.scrollbar().total, 3);
        s.deinit();
    }

    #[test]
    fn grow_prune_required_with_single_page() {
        let mut s = init_opts(Options {
            cols: 10,
            rows: 3,
            max_size: Some(0),
            max_lines: None,
        });
        let first = s.first().unwrap();
        assert_eq!(s.node_rows(first), 3);
        // Growing the active area beyond the page's capacity must allocate
        // even though no history can be pruned.
        s.grow().unwrap();
        assert_eq!(s.total_rows, 4);
        s.deinit();
    }

    #[test]
    fn scroll_minimum_row_delta() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        s.scroll(Scroll::DeltaRow(0));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn scroll_delta_row_back_overflow() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        s.scroll(Scroll::DeltaRow(-1000));
        assert_eq!(s.viewport(), Viewport::Top);
        assert_eq!(s.scrollbar().offset, 0);
        s.deinit();
    }

    #[test]
    fn scroll_delta_row_forward_into_active() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        s.scroll(Scroll::DeltaRow(-2));
        assert_eq!(s.viewport(), Viewport::Pin);
        s.scroll(Scroll::DeltaRow(100));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn scroll_to_pin_active_and_top() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();

        let pin = s.pin(active(0, 1)).unwrap();
        s.scroll(Scroll::Pin(pin));
        assert_eq!(s.viewport(), Viewport::Active);

        let top = s.first().unwrap();
        s.scroll(Scroll::Pin(Pin::new(top)));
        assert_eq!(s.viewport(), Viewport::Top);
        s.deinit();
    }

    #[test]
    fn scroll_to_row_middle_and_beyond() {
        let mut s = init(10, 3);
        s.grow_rows(20).unwrap();
        let total = s.total_rows;

        s.scroll(Scroll::Row(total / 2));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, total / 2);

        s.scroll(Scroll::Row(total));
        assert_eq!(s.viewport(), Viewport::Active);

        s.scroll(Scroll::Row(0));
        assert_eq!(s.viewport(), Viewport::Top);
        s.deinit();
    }

    #[test]
    fn scroll_to_row_without_scrollback() {
        let mut s = init_opts(Options {
            cols: 10,
            rows: 3,
            max_size: Some(0),
            max_lines: None,
        });
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::Row(1));
        assert_eq!(s.viewport(), Viewport::Active);
        assert_eq!(s.scrollbar().offset, 0);
        s.deinit();
    }

    #[test]
    fn jump_zero_and_minimum_prompt() {
        let mut s = init(10, 6);
        s.grow_rows(30).unwrap();
        let prompt = s.pin(screen(0, 10)).unwrap();
        {
            let page = s.page(prompt.node);
            unsafe {
                (*page.get_row(usize::from(prompt.y)))
                    .set_semantic_prompt(page::SemanticPrompt::Prompt)
            };
        }

        s.scroll(Scroll::Top);
        let before = s.scrollbar();
        s.scroll(Scroll::DeltaPrompt(0));
        assert_eq!(s.scrollbar(), before);

        s.scroll(Scroll::DeltaPrompt(1));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(s.scrollbar().offset, 10);
        s.deinit();
    }

    #[test]
    fn cell_screen_point_supports_long_scrollback() {
        let mut s = init(10, 4);
        s.grow_rows(2000).unwrap();
        let pin = s.pin(screen(1, s.total_rows as u32 - 1)).unwrap();
        let cell = s.get_cell(screen(1, s.total_rows as u32 - 1)).unwrap();
        assert_eq!(cell.screen_point(&s), screen(1, s.total_rows as u32 - 1));
        assert_eq!(pin.node, s.last().unwrap());
        s.deinit();
    }

    #[test]
    fn set_max_bytes_zero_and_lines() {
        let mut s = PageList::init(Options {
            cols: 20,
            rows: 4,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap();
        s.grow_rows(5000).unwrap();
        // No-scrollback mode hides page-granular extra capacity.
        assert_eq!(s.scrollbar().total, 4);
        assert_eq!(s.scrollbar().offset, 0);
        assert_eq!(s.scrollbar().len, 4);
        assert!(s.total_pages() <= 2);
        s.scroll(Scroll::DeltaRow(-1));
        assert_eq!(s.viewport(), Viewport::Active);
        s.set_max_bytes(Some(0));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn max_limits_are_independent_and_have_minimums() {
        let mut s = init(20, 4);
        s.grow_rows(5000).unwrap();
        let min_lines = usize::from(initial_capacity(20).rows);

        s.set_max_lines(Some(0));
        assert!(s.total_rows - usize::from(s.rows) <= min_lines);
        assert!(s.total_rows > usize::from(s.rows));

        let before_bytes = s.total_rows;
        s.set_max_bytes(Some(std_size() * 2));
        assert!(s.total_rows <= before_bytes);
        assert!(s.total_rows >= usize::from(s.rows));
        s.deinit();
    }

    #[test]
    fn max_lines_applies_to_clone() {
        let mut s = init(20, 4);
        s.grow_rows(5000).unwrap();
        let min_lines = usize::from(initial_capacity(20).rows);
        s.set_max_lines(Some(0));

        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate::default()),
                bot: None,
                tracked_pins: None,
            })
            .unwrap();
        assert!(cloned.total_rows - usize::from(cloned.rows) <= min_lines + min_lines);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn grow_prune_with_viewport_pin_not_in_pruned_page() {
        let mut s = init(20, 4);
        s.grow_rows(2000).unwrap();
        s.scroll(Scroll::Row(1));
        assert_eq!(s.viewport(), Viewport::Pin);
        let before = s.scrollbar().offset;

        s.set_max_bytes(Some(std_size() * 3));
        if s.first() != s.last() {
            assert!(s.scrollbar().offset <= before);
        }
        assert!(s.pin_is_valid(s.pin_get(s.viewport_pin())));
        s.deinit();
    }

    #[test]
    fn erase_rows_invalidates_viewport_offset_cache() {
        let mut s = init(10, 4);
        s.grow_rows(100).unwrap();
        s.scroll(Scroll::Row(5));
        let before = s.scrollbar().offset;
        s.erase_history(Some(screen(0, 1)));
        assert_eq!(s.scrollbar().offset, before.saturating_sub(2));
        s.deinit();
    }

    #[test]
    fn row_erasure_renews_page_generation() {
        let mut s = init(10, 4);
        let node = s.first().unwrap();
        let serial = s.node(node).serial;
        s.erase_row(active(0, 1)).unwrap();
        assert_ne!(s.node(node).serial, serial);
        assert!(!s.node_is_valid(node, serial));
        s.deinit();
    }

    #[test]
    fn trailing_row_truncation_renews_page_generation() {
        let mut s = init(10, 4);
        s.resize(Resize::rows(2)).unwrap();
        s.grow_rows(2).unwrap();
        s.resize(Resize::rows(4)).unwrap();
        let node = s.first().unwrap();
        let serial = s.node(node).serial;
        s.resize(Resize::rows(2)).unwrap();
        assert_ne!(s.node(node).serial, serial);
        s.deinit();
    }

    #[test]
    fn erase_row_with_tracked_pin_shifts() {
        let mut s = init(10, 5);
        let pin = s.pin(active(0, 3)).unwrap();
        let tracked = s.track_pin(pin);
        s.erase_row(active(0, 1)).unwrap();
        assert_eq!(s.pin_get(tracked).y, 2);
        s.deinit();
    }

    #[test]
    fn erase_row_with_tracked_pin_is_erased() {
        let mut s = init(10, 5);
        let pin = s.pin(active(0, 1)).unwrap();
        let tracked = s.track_pin(pin);
        s.erase_row(active(0, 1)).unwrap();
        assert_eq!(s.pin_get(tracked).y, 1);
        assert_eq!(s.pin_get(tracked).x, 0);
        s.deinit();
    }

    #[test]
    fn erase_active_one_row() {
        let mut s = init(10, 1);
        s.erase_active(0);
        assert_eq!(s.total_rows, 1);
        assert_eq!(s.total_rows(), 1);
        s.deinit();
    }

    #[test]
    fn clone_partial_left_right_and_both() {
        let mut s = multi_page(4, 4, 3, 4);

        let mut right = s
            .clone(Clone {
                top: screen(0, 2),
                bot: Some(screen(0, 5)),
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(right.total_rows, 4);
        let pin = right.pin(screen(0, 0)).unwrap();
        assert_eq!(cell_cp(&mut right, pin), 'C' as u32);
        right.deinit();

        let mut left = s
            .clone(Clone {
                top: screen(0, 0),
                bot: Some(screen(0, 5)),
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(left.total_rows, 6);
        let pin = left.pin(screen(0, 5)).unwrap();
        assert_eq!(cell_cp(&mut left, pin), 'F' as u32);
        left.deinit();

        let mut both = s
            .clone(Clone {
                top: screen(0, 1),
                bot: Some(screen(0, 6)),
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(both.total_rows, 6);
        let pin = both.pin(screen(0, 0)).unwrap();
        assert_eq!(cell_cp(&mut both, pin), 'B' as u32);
        let pin = both.pin(screen(0, 5)).unwrap();
        assert_eq!(cell_cp(&mut both, pin), 'G' as u32);
        both.deinit();
        s.deinit();
    }

    #[test]
    fn clone_does_not_remap_pin_outside_area() {
        let mut s = multi_page(4, 4, 3, 4);
        let pin = s.pin(screen(0, 8)).unwrap();
        let tracked = s.track_pin(pin);
        let mut remap = TrackedPinsRemap::new();
        let mut cloned = s
            .clone(Clone {
                top: screen(0, 0),
                bot: Some(screen(0, 3)),
                tracked_pins: Some(&mut remap),
            })
            .unwrap();
        assert!(!remap.contains_key(&tracked));
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn reset_across_two_pages() {
        let mut s = init(50, 100);
        // Find a capacity where the viewport spans at least two pages.
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        let pages = s.total_pages();
        assert!(pages >= 2);
        s.reset();
        assert!(s.total_pages() >= 1);
        assert_eq!(s.total_rows, 100);
        s.deinit();
    }

    #[test]
    fn reset_tracked_pins_to_top_left() {
        let mut s = init(10, 4);
        s.grow_rows(100).unwrap();
        let p1 = s.track_pin(s.pin(screen(1, 1)).unwrap());
        let p2 = s.track_pin(s.pin(active(2, 2)).unwrap());
        s.reset();
        let first = s.first().unwrap();
        for id in [p1, p2] {
            let pin = s.pin_get(id);
            assert_eq!((pin.node, pin.x, pin.y), (first, 0, 0));
            assert!(pin.garbage);
        }
        s.deinit();
    }

    #[test]
    fn split_middle_page_preserves_order() {
        let mut s = multi_page(4, 4, 3, 4);
        let first = s.first().unwrap();
        let middle = s.next_node(first).unwrap();
        let last = s.next_node(middle).unwrap();
        let pin = s.pin(screen(0, 6)).unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.first(), Some(first));
        assert_eq!(s.last(), Some(last));
        assert_eq!(s.next_node(first), Some(middle));
        assert_eq!(s.next_node(middle).map(|id| s.node_rows(id)), Some(2));
        s.deinit();
    }

    #[test]
    fn split_first_page_keeps_original_first() {
        let mut s = multi_page(4, 4, 3, 4);
        let first = s.first().unwrap();
        let pin = s.pin(screen(0, 2)).unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.first(), Some(first));
        assert_eq!(s.node_rows(first), 2);
        s.deinit();
    }

    #[test]
    fn split_multiple_tracked_pins_across_regions() {
        let mut s = multi_page(4, 4, 2, 4);
        let node = s.first().unwrap();
        let before = s.track_pin(Pin::at(node, 0, 1));
        let at = s.track_pin(Pin::at(node, 0, 2));
        let after = s.track_pin(Pin::at(node, 0, 3));
        let pin = Pin::at(node, 0, 2);
        s.split(pin).unwrap();
        assert_eq!(s.pin_get(before).node, node);
        assert_eq!(s.pin_get(before).y, 1);
        assert_ne!(s.pin_get(at).node, node);
        assert_eq!(s.pin_get(at).y, 0);
        assert_eq!(s.pin_get(after).node, s.pin_get(at).node);
        assert_eq!(s.pin_get(after).y, 1);
        s.deinit();
    }

    #[test]
    fn split_tracked_viewport_pin() {
        let mut s = multi_page(4, 4, 3, 4);
        let node = s.first().unwrap();
        let pin = Pin::at(node, 0, 2);
        *s.pin_mut(s.viewport_pin()) = pin;
        s.viewport = Viewport::Pin;
        s.split(pin).unwrap();
        assert_ne!(s.pin_get(s.viewport_pin()).node, node);
        assert_eq!(s.pin_get(s.viewport_pin()).y, 0);
        s.deinit();
    }

    #[test]
    fn compact_then_reset_and_clone() {
        let mut s = init(10, 4);
        let node = s.first().unwrap();
        let compacted = s.compact(node).unwrap();
        if let Some(new) = compacted {
            assert_eq!(s.node(new).owned, Owned::Heap);
            let mut cloned = s
                .clone(Clone {
                    top: screen(0, 0),
                    bot: None,
                    tracked_pins: None,
                })
                .unwrap();
            assert_eq!(cloned.total_rows, s.total_rows);
            cloned.deinit();
            s.reset();
            assert_eq!(s.total_rows, 4);
        }
        s.deinit();
    }

    #[test]
    fn compact_oversized_page() {
        let mut s = init(10, 4);
        s.grow_rows(2000).unwrap();
        fill_last_page(&mut s);
        let node = s.get_top_left(Tag::Active).node;
        let size = Page::layout(s.node_capacity(node)).total_size;
        let compacted = s.compact(node).unwrap();
        if let Some(new) = compacted {
            assert!(Page::layout(s.node_capacity(new)).total_size < size);
            assert_eq!(s.node(new).owned, Owned::Heap);
        }
        s.deinit();
    }

    #[test]
    fn destroyed_pool_page_reuse_is_zeroed() {
        let mut s = init(10, 4);
        s.grow_rows(2000).unwrap();
        s.erase_history(None);
        s.grow_rows(100).unwrap();
        // Any page handed back out must be zeroed before use.
        let mut current = s.first();
        while let Some(id) = current {
            let page = s.node_mut(id).page();
            let cells = unsafe { page.get_cells(page.get_row(0)) };
            assert!(cells.iter().all(|cell| cell.is_zero()));
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn memory_pool_fast_path_does_not_allocate() {
        let mut s = init(80, 24);
        s.grow_rows(1000).unwrap();
        let free_before = s.free_pool_pages();
        let pages_before = s.total_pages();
        s.grow_rows(2000).unwrap();
        assert!(s.total_pages() >= pages_before);
        assert!(s.free_pool_pages() <= free_before + s.total_pages());
        s.deinit();
    }

    #[test]
    fn scale_usage_scales_and_caps() {
        let usage = page::Usage {
            styles: page::Amount {
                used: 300,
                capacity: 1000,
            },
            grapheme_bytes: page::Amount {
                used: 100,
                capacity: 1000,
            },
            string_bytes: page::Amount {
                used: 200,
                capacity: 1000,
            },
            hyperlink_set: page::Amount {
                used: 50,
                capacity: 1000,
            },
            hyperlink_map: page::Amount {
                used: 10,
                capacity: 1000,
            },
        };
        let scaled = scale_usage(usage, 450, 600);
        assert_eq!(scaled.styles.used, 400);
        assert_eq!(scaled.grapheme_bytes.used, 133);
        assert_eq!(scaled.string_bytes.used, 266);
        assert_eq!(scaled.hyperlink_set.used, 66);
        assert_eq!(scaled.hyperlink_map.used, 13);

        let capped = scale_usage(usage, 1, 1_000_000);
        assert_eq!(capped.styles.used, capped.styles.capacity);
        assert_eq!(capped.grapheme_bytes.used, capped.grapheme_bytes.capacity);
    }

    #[test]
    fn resize_more_cols_remaps_pins_in_backfill_path() {
        let cols: CellCountInt = 5;
        let cap = initial_capacity(cols);
        let mut s = init(cols, cap.rows);
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        let first = s.first().unwrap();
        let second = s.last().unwrap();
        s.erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));
        assert!(s.node_rows(first) < usize::from(s.node_capacity(first).rows));

        let tracked = s.track_pin(Pin::at(second, 0, 0));
        let rac = s.pin_row_and_cell(s.pin_get(tracked));
        unsafe { *rac.cell = PageCell::init('X' as u32) };

        s.resize(Resize::cols(cols + 1)).unwrap();
        let pin = s.pin_get(tracked);
        assert!(s.pin_is_valid(pin));
        let rac = s.pin_row_and_cell(pin);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'X' as u32);
        s.deinit();
    }

    #[test]
    fn increase_capacity_graphemes_and_strings() {
        let mut s = init(10, 3);
        let node = s.first().unwrap();
        let node = s
            .increase_capacity(node, Some(IncreaseCapacity::GraphemeBytes))
            .unwrap();
        let node = s
            .increase_capacity(node, Some(IncreaseCapacity::StringBytes))
            .unwrap();
        let cap = s.node_capacity(node);
        assert!(cap.grapheme_bytes >= STD_CAPACITY.grapheme_bytes);
        assert!(cap.string_bytes >= STD_CAPACITY.string_bytes);
        s.deinit();
    }

    #[test]
    fn increase_capacity_out_of_space_at_max() {
        let mut cap = STD_CAPACITY;
        cap.styles = u16::MAX;
        let mut builder = Builder::init(Options::new(10, 3)).unwrap();
        let node2 = builder.allocate_page(cap).unwrap();
        builder.page(node2).size.rows = 3;
        let mut s = builder.finish().unwrap();
        assert_eq!(
            s.increase_capacity(node2, Some(IncreaseCapacity::Styles)),
            Err(IncreaseCapacityError::OutOfSpace)
        );
        s.deinit();
    }

    #[test]
    fn increase_capacity_multi_page() {
        let mut s = multi_page(4, 4, 3, 4);
        let middle = s.next_node(s.first().unwrap()).unwrap();
        let tracked = s.track_pin(Pin::at(middle, 0, 2));
        let new = s
            .increase_capacity(middle, Some(IncreaseCapacity::Styles))
            .unwrap();
        assert_eq!(s.pin_get(tracked).node, new);
        assert_eq!(s.pin_get(tracked).y, 2);
        assert_eq!(s.node_rows(new), 4);
        assert_eq!(s.total_pages(), 3);
        s.deinit();
    }

    #[test]
    fn increase_capacity_after_col_shrink() {
        let mut s = init(10, 3);
        s.resize(Resize::cols(5)).unwrap();
        let node = s.first().unwrap();
        let old = s.node_capacity(node);
        let new = s
            .increase_capacity(node, Some(IncreaseCapacity::Styles))
            .unwrap();
        let cap = s.node_capacity(new);
        assert!(cap.styles > old.styles);
        assert_eq!(s.node_cols(new), 5);
        s.deinit();
    }

    #[test]
    fn page_iterator_history_and_reverse() {
        let mut s = multi_page(4, 4, 3, 4);

        let mut it = s.page_iterator(
            Direction::RightDown,
            Point::History(Coordinate::default()),
            None,
        );
        let mut chunks = 0;
        let mut rows = 0;
        while let Some(chunk) = it.next(&s) {
            chunks += 1;
            rows += chunk.len();
        }
        assert_eq!(chunks, 2);
        assert_eq!(rows, 8);

        let mut it = s.page_iterator(
            Direction::LeftUp,
            Point::Screen(Coordinate::default()),
            None,
        );
        let mut reverse = Vec::new();
        while let Some(chunk) = it.next(&s) {
            reverse.push(chunk.node);
        }
        assert_eq!(reverse.len(), 3);
        assert_eq!(reverse[0], s.last().unwrap());
        assert_eq!(reverse[2], s.first().unwrap());
        s.deinit();
    }

    #[test]
    fn page_iterator_reverse_count_includes_row_zero() {
        let mut s = init(10, 6);
        let pin = s.pin(screen(0, 2)).unwrap();
        let mut it = s.pin_page_iterator_count(pin, Direction::LeftUp, 3);
        let mut total = 0;
        while let Some(chunk) = it.next(&s) {
            total += chunk.len();
        }
        assert_eq!(total, 3);
        s.deinit();
    }

    #[test]
    fn prompt_iterator_continuation_at_start() {
        let mut s = init(10, 5);
        for (y, prompt) in [
            (0, page::SemanticPrompt::PromptContinuation),
            (1, page::SemanticPrompt::Prompt),
            (2, page::SemanticPrompt::None),
            (3, page::SemanticPrompt::Prompt),
        ] {
            let pin = s.pin(active(0, y)).unwrap();
            unsafe { (*s.page(pin.node).get_row(usize::from(pin.y))).set_semantic_prompt(prompt) };
        }

        let start = s.pin(active(0, 0)).unwrap();
        let mut it = s.pin_prompt_iterator(start, Direction::RightDown, None);
        assert_eq!(it.next(&s).map(|p| p.y), Some(0));
        assert_eq!(it.next(&s).map(|p| p.y), Some(1));
        assert_eq!(it.next(&s).map(|p| p.y), Some(3));
        assert_eq!(it.next(&s), None);
        s.deinit();
    }

    #[test]
    fn prompt_iterator_with_prompt_before_continuation() {
        let mut s = init(10, 5);
        for (y, prompt) in [
            (0, page::SemanticPrompt::Prompt),
            (1, page::SemanticPrompt::PromptContinuation),
            (2, page::SemanticPrompt::PromptContinuation),
            (3, page::SemanticPrompt::None),
            (4, page::SemanticPrompt::Prompt),
        ] {
            let pin = s.pin(active(0, y)).unwrap();
            unsafe { (*s.page(pin.node).get_row(usize::from(pin.y))).set_semantic_prompt(prompt) };
        }

        let start = s.pin(active(0, 0)).unwrap();
        let mut it = s.pin_prompt_iterator(start, Direction::RightDown, None);
        assert_eq!(it.next(&s).map(|p| p.y), Some(0));
        assert_eq!(it.next(&s).map(|p| p.y), Some(4));
        s.deinit();
    }

    #[test]
    fn prompt_iterator_limits_are_inclusive() {
        let mut s = init(10, 6);
        for y in [0, 2, 4] {
            let pin = s.pin(active(0, y)).unwrap();
            unsafe {
                (*s.page(pin.node).get_row(usize::from(pin.y)))
                    .set_semantic_prompt(page::SemanticPrompt::Prompt)
            };
        }
        let start = s.pin(active(0, 0)).unwrap();
        let limit = s.pin(active(0, 2)).unwrap();
        let mut it = s.pin_prompt_iterator(start, Direction::RightDown, Some(limit));
        assert_eq!(it.next(&s).map(|p| p.y), Some(0));
        assert_eq!(it.next(&s).map(|p| p.y), Some(2));
        assert_eq!(it.next(&s), None);

        let start = s.pin(active(0, 4)).unwrap();
        let limit = s.pin(active(0, 2)).unwrap();
        let mut it = s.pin_prompt_iterator(start, Direction::LeftUp, Some(limit));
        assert_eq!(it.next(&s).map(|p| p.y), Some(4));
        assert_eq!(it.next(&s).map(|p| p.y), Some(2));
        assert_eq!(it.next(&s), None);
        s.deinit();
    }

    #[test]
    fn erase_resets_viewport_to_active_when_inside_active() {
        let mut s = init(10, 5);
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::Row(8));
        assert_eq!(s.viewport(), Viewport::Pin);
        s.erase_history(None);
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn erase_row_bounded_full_page_shift_invalidates_cache() {
        let mut s = init(10, 4);
        s.grow_rows(10).unwrap();
        s.scroll(Scroll::Row(3));
        let before = s.scrollbar().offset;
        s.erase_row_bounded(screen(0, 3), 10).unwrap();
        assert!(s.scrollbar().offset <= before);
        s.deinit();
    }

    #[test]
    fn clone_partial_trimmed_left_reclaims_styles() {
        let mut s = init(10, 6);
        {
            let page = s.page(s.first().unwrap());
            let mut style = style::Style::default();
            style.set_bold(true);
            let id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            let rac = page.get_row_and_cell(0, 0);
            unsafe {
                (*rac.cell).set_codepoint('A' as u32);
                (*rac.cell).set_style_id(id);
            }
        }
        let mut cloned = s
            .clone(Clone {
                top: screen(0, 1),
                bot: None,
                tracked_pins: None,
            })
            .unwrap();
        let page = cloned.page(cloned.first().unwrap());
        assert_eq!(page.styles.count(), 0);
        assert_eq!(page.usage().styles.used, 0);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn resize_less_and_more_rows_and_cols() {
        let mut s = init(10, 6);
        for y in 0..6 {
            let pin = s.pin(active(0, y)).unwrap();
            set_cell_cp(&mut s, pin, 'A' as u32 + y);
        }
        s.resize(Resize {
            cols: Some(5),
            rows: Some(3),
            reflow: false,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!((s.cols, s.rows, s.total_rows), (5, 3, 6));

        s.resize(Resize {
            cols: Some(12),
            rows: Some(6),
            reflow: false,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!((s.cols, s.rows), (12, 6));
        assert_eq!(s.total_rows, 6);
        let pin = s.pin(active(0, 5)).unwrap();
        assert_eq!(cell_cp(&mut s, pin), 'F' as u32);
        s.deinit();
    }

    #[test]
    fn resize_empty_screen() {
        let mut s = init(10, 5);
        s.resize(Resize::rows(10)).unwrap();
        s.resize(Resize::rows(2)).unwrap();
        assert_eq!(s.rows, 2);
        assert_eq!(s.total_rows, 2);
        s.deinit();
    }

    #[test]
    fn resize_more_rows_adds_blank_rows_when_cursor_at_bottom() {
        let mut s = init(10, 3);
        let cursor = ResizeCursor {
            x: 0,
            y: 2,
            pin: None,
        };
        s.resize(Resize {
            rows: Some(5),
            reflow: false,
            cursor: Some(cursor),
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.rows, 5);
        assert_eq!(s.total_rows, 5);
        s.deinit();
    }

    #[test]
    fn erase_row_recycled_row_has_default_metadata() {
        let mut s = init(10, 4);
        {
            let page = s.page(s.first().unwrap());
            let rac = page.get_row_and_cell(0, 1);
            unsafe {
                (*rac.row).set_wrap(true);
                (*rac.row).set_wrap_continuation(true);
                (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt);
            }
        }
        s.erase_row(active(0, 1)).unwrap();
        let page = s.page(s.first().unwrap());
        let row = unsafe { &*page.get_row(3) };
        assert!(!row.wrap());
        assert!(!row.wrap_continuation());
        assert_eq!(row.semantic_prompt(), page::SemanticPrompt::None);
        s.deinit();
    }

    #[test]
    fn split_retired_rows_have_default_state() {
        let mut s = init(10, 8);
        {
            let page = s.page(s.first().unwrap());
            for y in 4..8 {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    (*rac.row).set_wrap(true);
                    (*rac.row).set_wrap_continuation(true);
                    (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt);
                    *rac.cell = PageCell::init('Z' as u32);
                }
            }
        }
        let pin = s.pin(active(0, 4)).unwrap();
        s.split(pin).unwrap();
        let page = s.page(s.first().unwrap());
        let rows =
            unsafe { std::slice::from_raw_parts(page.get_row(0), usize::from(page.capacity.rows)) };
        for row in rows.iter().take(8).skip(4) {
            assert!(!row.wrap());
            assert!(!row.wrap_continuation());
            assert_eq!(row.semantic_prompt(), page::SemanticPrompt::None);
        }
        s.deinit();
    }

    #[test]
    fn compact_after_increase_capacity() {
        let mut s = init(10, 4);
        let node = s
            .increase_capacity(s.first().unwrap(), Some(IncreaseCapacity::Styles))
            .unwrap();
        let size = Page::layout(s.node_capacity(node)).total_size;
        let compacted = s.compact(node).unwrap();
        if let Some(new) = compacted {
            assert!(Page::layout(s.node_capacity(new)).total_size < size);
        }
        s.deinit();
    }

    #[test]
    fn grow_carries_used_capacity_to_next_page() {
        let mut s = init(10, 3);
        let node = s
            .increase_capacity(s.first().unwrap(), Some(IncreaseCapacity::Styles))
            .unwrap();
        let cap = s.node_capacity(node);
        fill_last_page(&mut s);
        let rows = s.node_rows(node);

        // Use enough unique styles that the page is not "mostly unused".
        let mut ids = Vec::new();
        {
            let page = s.page(node);
            for i in 0..(rows.min(usize::from(cap.styles) / 2)) {
                let mut style = style::Style::default();
                style.set_fg_color(style::Color::palette((i % 256) as u8));
                let id = unsafe { page.styles.add(page.memory, style) }.unwrap();
                ids.push(id);
            }
        }
        for (y, id) in ids.iter().enumerate() {
            let pin = Pin::at(node, 0, y as CellCountInt);
            let rac = s.pin_row_and_cell(pin);
            unsafe {
                (*rac.cell).set_codepoint('A' as u32);
                (*rac.cell).set_style_id(*id);
            }
        }
        let used = s.node_capacity(node).styles;
        let next = s.grow().unwrap().unwrap();
        assert!(s.node_capacity(next).styles >= used);
        s.deinit();
    }
}

#[cfg(test)]
mod stage5_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn grow_cold_pages(s: &mut PageList, count: usize) {
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= count {
                return;
            }
            s.grow().unwrap();
        }
    }

    fn fill_last_page(s: &mut PageList) {
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
    }

    #[test]
    fn incremental_compression_skips_visible_history() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 3);

        let initial_activity = s.compression_activity();
        assert!(initial_activity > 0);
        s.scroll(Scroll::Top);
        let top_activity = s.compression_activity();
        assert_ne!(top_activity, initial_activity);
        assert_eq!(
            s.compress(CompressionMode::Drain),
            IncrementalCompressionResult::Complete
        );

        let first = s.first().unwrap();
        let second = s.next_node(first).unwrap();
        assert_eq!(s.get_top_left(Tag::Viewport).node, first);
        assert_eq!(s.get_bottom_right(Tag::Viewport).unwrap().node, first);
        assert!(!s.node(first).is_compressed());

        let mut eligible = CompressionIterator::init(&s);
        let mut compressed = 0;
        while let Some(node) = eligible.next(&s) {
            compressed += 1;
            assert!(s.node(node).is_compressed());
        }
        assert!(compressed > 0);

        s.scroll(Scroll::Row(s.node_rows(first)));
        assert_eq!(s.get_top_left(Tag::Viewport).node, second);
        let _ = s.page(second);
        assert!(!s.node(second).is_compressed());
        let _ = s.compress(CompressionMode::Drain);
        assert!(s.node(first).is_compressed());
        assert!(!s.node(second).is_compressed());

        s.scroll(Scroll::Active);
        let _ = s.compress(CompressionMode::Drain);
        assert!(s.node(second).is_compressed());
        assert!(!s.page_compression.did_compress);
        assert!(!s.page_compression.verifying);
        assert_eq!(s.page_compression.last_serial, None);
        assert_eq!(s.page_compression.next_serial, 0);
        s.deinit();
    }

    #[test]
    fn owns_incremental_compression_state() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);
        let state = IncrementalCompressionState {
            did_compress: true,
            verifying: true,
            activity_serial: 42,
            last_serial: Some(42),
            next_serial: 43,
            resume: None,
        };

        s.page_compression = state;
        s.scroll(Scroll::Top);
        assert_eq!(s.page_compression.activity_serial, 43);
        assert!(!s.page_compression.did_compress);
        assert!(!s.page_compression.verifying);
        assert_eq!(s.page_compression.last_serial, None);

        s.page_compression = state;
        s.scroll(Scroll::Active);
        assert_eq!(s.page_compression.activity_serial, 43);

        s.page_compression = state;
        s.resize(Resize::rows(24)).unwrap();
        assert_eq!(s.page_compression.activity_serial, 43);

        s.page_compression = state;
        s.reset();
        assert_eq!(s.page_compression.activity_serial, 42);

        s.page_compression = state;
        assert_eq!(
            s.compress(CompressionMode::Full),
            IncrementalCompressionResult::Complete
        );
        assert_eq!(s.page_compression.activity_serial, 42);
        assert_eq!(s.page_compression.last_serial, None);

        s.page_compression = state;
        let mut cloned = s
            .clone(Clone {
                top: Point::Active(Coordinate::default()),
                bot: None,
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(cloned.page_compression.activity_serial, 0);
        assert_eq!(cloned.page_compression.last_serial, None);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn replacements_mark_activity_and_preserve_state() {
        let mut s = init(80, 24);
        let state = IncrementalCompressionState {
            did_compress: false,
            verifying: true,
            activity_serial: 42,
            last_serial: Some(7),
            next_serial: 8,
            resume: None,
        };

        s.page_compression = state;
        let replacement = s.increase_capacity(s.first().unwrap(), None).unwrap();
        assert_eq!(s.page_compression.activity_serial, 43);
        assert_eq!(s.page_compression.last_serial, Some(7));
        assert_eq!(s.page_compression.next_serial, 8);
        assert!(s.page_compression.verifying);

        s.page_compression = state;
        let clamped = s.compact(replacement).unwrap().unwrap_or(replacement);
        assert_eq!(s.page_compression.activity_serial, 43);
        assert_eq!(s.page_compression.last_serial, Some(7));
        assert_eq!(s.page_compression.next_serial, 8);
        let _ = clamped;
        s.deinit();
    }

    #[test]
    fn scrolling_within_captured_pages_preserves_compression_progress() {
        let mut list = init(80, 24);
        grow_cold_pages(&mut list, 4);
        list.scroll(Scroll::Top);
        list.compress(CompressionMode::Incremental);
        let activity = list.compression_activity();
        let marker = list.page_compression.last_serial;
        assert!(marker.is_some());

        list.scroll(Scroll::DeltaRow(-1)); // clamped at the top
        list.scroll(Scroll::DeltaRow(1));
        list.set_compression_overscan(0, 1);
        let boundary = list.node_rows(list.first().unwrap());
        list.scroll(Scroll::Row(boundary - 25));
        assert_eq!(list.compression_activity(), activity);
        assert_eq!(list.page_compression.last_serial, marker);

        // Only the overscan row enters the second page.
        list.scroll(Scroll::Row(boundary - 24));
        assert_eq!(list.compression_activity(), activity + 1);
        assert!(list.page_compression.last_serial.is_none());
        list.scroll(Scroll::DeltaRow(1));
        assert_eq!(list.compression_activity(), activity + 1);

        // The top leaves the first page, making it eligible again.
        list.scroll(Scroll::Row(boundary));
        assert_eq!(list.compression_activity(), activity + 2);
        list.compress(CompressionMode::Drain);
        assert!(list.node(list.first().unwrap()).is_compressed());
    }

    #[test]
    fn unsuccessful_prompt_jump_keeps_offscreen_pages_compressed() {
        let mut list = init(80, 1);
        grow_cold_pages(&mut list, 2);
        let first = list.first().unwrap();
        let next = list.next_node(first).unwrap();
        let y = list.node_rows(first) - 1;
        unsafe { (*list.page(first).get_row(y)).set_semantic_prompt(page::SemanticPrompt::Prompt) };
        list.scroll(Scroll::Row(y));
        list.compress(CompressionMode::Drain);
        let activity = list.compression_activity();
        list.scroll(Scroll::DeltaPrompt(1));
        assert_eq!(list.compression_activity(), activity);
        assert!(list.node(next).is_compressed());
    }

    #[test]
    #[ignore = "release scroll compression scheduling benchmark"]
    fn benchmark_scroll_compression_scheduling() {
        use std::time::Instant;

        let mut list = init(80, 24);
        for _ in 0..256 {
            let cap = initial_capacity(80);
            let mut allocation = list.allocate_page(cap).unwrap();
            allocation.page().size.rows = cap.rows;
            allocation
                .finalize(
                    AllocationLocation::Prepend,
                    FinalizeOptions { compress: true },
                )
                .unwrap();
        }
        list.scroll(Scroll::Top);
        let _ = list.page(list.first().unwrap());
        list.compress(CompressionMode::Drain);
        let mut completed = list.compression_activity();
        let mut samples = Vec::new();
        let mut sweeps = 0;
        for _ in 0..11 {
            let start = Instant::now();
            for _ in 0..100 {
                for delta in [1, -1] {
                    list.scroll(Scroll::DeltaRow(delta));
                    // Model the IO scheduler with enough idle time to finish.
                    if list.compression_activity() != completed {
                        list.compress(CompressionMode::Drain);
                        completed = list.compression_activity();
                        sweeps += 1;
                    }
                    std::hint::black_box(&list);
                }
            }
            samples.push(start.elapsed() / 200);
        }
        samples.sort_unstable();
        eprintln!("sweeps={sweeps} median per scroll={:?}", samples[5]);
    }

    #[test]
    #[ignore = "release incremental compression benchmark"]
    fn benchmark_incremental_compression_traversal() {
        use std::time::Instant;

        let mut list = init(80, 24);
        for pages in [64, 256, 1024] {
            while list.total_pages() <= pages {
                let mut allocation = list.allocate_page(initial_capacity(80)).unwrap();
                allocation.page().size.rows = 1;
                allocation
                    .finalize(
                        AllocationLocation::Prepend,
                        FinalizeOptions { compress: true },
                    )
                    .unwrap();
            }
            // Already compressed: time the two incremental passes, not LZ4.
            assert_eq!(list.memory_stats().compressed_pages, pages);
            let mut samples = Vec::new();
            for _ in 0..11 {
                let start = Instant::now();
                for _ in 0..50 {
                    assert_eq!(
                        list.compress(CompressionMode::Drain),
                        IncrementalCompressionResult::Complete
                    );
                }
                samples.push(start.elapsed() / 50);
            }
            samples.sort_unstable();
            eprintln!("pages={pages} median={:?}", samples[5]);
        }
    }

    #[test]
    fn incremental_compression_bounds_inspected_pages() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, INCREMENTAL_COMPRESSION_MAX_INSPECTED + 1);

        let _ = s.compress(CompressionMode::Full);
        s.page_compression.reset();
        s.page_compression.mark_activity();
        assert_eq!(
            s.memory_stats().compressed_pages,
            INCREMENTAL_COMPRESSION_MAX_INSPECTED + 1
        );

        let mut expected_last = s.first().unwrap();
        for _ in 1..INCREMENTAL_COMPRESSION_MAX_INSPECTED {
            expected_last = s.next_node(expected_last).unwrap();
        }

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert_eq!(
            s.page_compression.last_serial,
            Some(s.node(expected_last).serial)
        );

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.page_compression.verifying);
        assert_eq!(s.page_compression.last_serial, None);

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Complete
        );
        s.deinit();
    }

    #[test]
    fn incremental_compression_advances_after_failure() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);

        let first = s.first().unwrap();
        let second = s.next_node(first).unwrap();
        {
            // Fill the first page with pseudo-random data so it does not
            // compress well.
            let page = s.page(first);
            let len = Page::layout(page.capacity).total_size;
            let bytes = unsafe { std::slice::from_raw_parts_mut(page.memory, len) };
            let mut state = 0x494E_4352u32;
            for b in bytes.iter_mut() {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = (state >> 24) as u8;
            }
        }

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(!s.node(first).is_compressed());

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(second).is_compressed());
        s.deinit();
    }

    #[test]
    fn incremental_compression_survives_pruning_the_next_page_without_allocation() {
        let mut list = init(80, 24);
        grow_cold_pages(&mut list, 4);
        let generation = list.page_serial();
        let first = list.first().unwrap();
        let next = list.next_node(first).unwrap();
        let survivor = list.next_node(next).unwrap();
        assert_eq!(
            list.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(list.node(first).is_compressed());

        list.set_max_bytes(Some(list.page_size() - 2 * std_size()));
        assert_eq!(list.first(), Some(survivor));
        assert_eq!(list.page_serial(), generation);
        assert_eq!(
            list.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(list.node(survivor).is_compressed());
    }

    #[test]
    fn incremental_compression_restarts_after_replacement() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());
        let old_serial = s.node(first).serial;

        let mut replacement = first;
        while Page::layout(s.node_capacity(replacement)).total_size <= std_size() {
            replacement = s
                .increase_capacity(replacement, Some(IncreaseCapacity::GraphemeBytes))
                .unwrap();
        }
        assert_ne!(s.node(replacement).serial, old_serial);
        assert!(!s.node(replacement).is_compressed());

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(replacement).is_compressed());
        s.deinit();
    }

    #[test]
    fn incremental_compression_restarts_after_reset() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(s.first().unwrap()).is_compressed());

        s.reset();
        grow_cold_pages(&mut s, 1);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(s.first().unwrap()).is_compressed());
        s.deinit();
    }

    #[test]
    fn incremental_compression_keeps_progress_after_tail_growth() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, INCREMENTAL_COMPRESSION_MAX_INSPECTED + 1);
        let _ = s.compress(CompressionMode::Full);
        s.page_compression.reset();
        s.page_compression.mark_activity();

        let mut expected_last = s.first().unwrap();
        for _ in 1..INCREMENTAL_COMPRESSION_MAX_INSPECTED {
            expected_last = s.next_node(expected_last).unwrap();
        }

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert_eq!(
            s.page_compression.last_serial,
            Some(s.node(expected_last).serial)
        );

        let next_serial = s.page_serial();
        while s.page_serial() == next_serial {
            s.grow().unwrap();
        }
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.page_compression.verifying);
        s.deinit();
    }

    #[test]
    fn partial_erase_restarts_compression_before_continuation() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, INCREMENTAL_COMPRESSION_MAX_INSPECTED + 1);
        let _ = s.compress(CompressionMode::Full);

        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());

        let mut marker = first;
        for _ in 1..INCREMENTAL_COMPRESSION_MAX_INSPECTED {
            marker = s.next_node(marker).unwrap();
        }
        s.page_compression = IncrementalCompressionState {
            did_compress: false,
            verifying: true,
            activity_serial: s.compression_activity(),
            last_serial: Some(s.node(marker).serial),
            next_serial: s.page_serial(),
            resume: None,
        };

        let activity = s.page_compression.activity_serial;
        s.erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));
        assert!(!s.node(first).is_compressed());
        assert_ne!(activity, s.page_compression.activity_serial);

        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(first).is_compressed());
        s.deinit();
    }

    #[test]
    fn bounded_pruning_after_partial_erase_preserves_live_serials() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        let first = s.first().unwrap();
        let old_serial = s.node(first).serial;
        let old_rows = s.node_rows(first);

        s.erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));
        assert_eq!(s.first(), Some(first));
        assert_eq!(s.node_rows(first), old_rows - 1);
        assert!(!s.node_is_valid(first, old_serial));

        fill_last_page(&mut s);
        s.grow().unwrap();
        for id in [s.first().unwrap(), s.last().unwrap()] {
            let serial = s.node(id).serial;
            assert!(serial >= s.page_serial_epoch());
            assert!(serial < s.page_serial());
            assert!(s.node_is_valid(id, serial));
        }
        s.deinit();
    }
}

#[cfg(test)]
mod stage6_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn screen(x: CellCountInt, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    fn set_cell(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            *rac.cell = PageCell::init(cp);
        }
    }

    fn cell_cp(list: &mut PageList, pin: Pin) -> u32 {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            (*rac.cell).codepoint()
        }
    }

    fn two_widths(width_a: CellCountInt, width_b: CellCountInt) -> PageList {
        let mut builder = Builder::init(Options::new(width_b, 2)).unwrap();
        let a = builder
            .allocate_page(Capacity {
                cols: width_a,
                rows: 2,
                ..STD_CAPACITY
            })
            .unwrap();
        builder.page(a).size.rows = 2;
        let b = builder
            .allocate_page(Capacity {
                cols: width_b,
                rows: 2,
                ..STD_CAPACITY
            })
            .unwrap();
        builder.page(b).size.rows = 2;
        builder.finish().unwrap()
    }

    #[test]
    fn pin_row_movement_clamps_across_mixed_width_pages() {
        let mut s = two_widths(2, 4);
        let start = Pin::at(s.first().unwrap(), 1, 1);
        let down = s.pin_down(start, 2).unwrap();
        assert_eq!(down.node, s.last().unwrap());
        assert_eq!((down.x, down.y), (1, 1));

        let wide = Pin::at(s.last().unwrap(), 3, 0);
        let up = s.pin_up(wide, 1).unwrap();
        assert_eq!(up.node, s.first().unwrap());
        assert_eq!((up.x, up.y), (1, 1));
        s.deinit();
    }

    #[test]
    fn pin_wrapping_crosses_mixed_width_pages() {
        let mut s = two_widths(2, 4);
        let start = Pin::at(s.first().unwrap(), 0, 0);
        let right = s.pin_right_wrap(start, 5).unwrap();
        assert_eq!(right.node, s.last().unwrap());
        assert_eq!((right.x, right.y), (1, 0));

        let left = s.pin_left_wrap(right, 5).unwrap();
        assert_eq!(left.node, s.first().unwrap());
        assert_eq!((left.x, left.y), (0, 0));
        s.deinit();
    }

    #[test]
    fn pin_rejects_columns_beyond_mixed_width_page_bounds() {
        let mut s = two_widths(2, 4);
        assert!(s.pin(screen(2, 0)).is_none());
        assert!(s.pin(screen(3, 0)).is_none());
        assert!(s.pin(screen(3, 2)).is_some());
        assert!(s.pin(screen(1, 1)).is_some());
        assert!(s.pin(screen(2, 2)).is_some());
        assert!(s.pin(screen(0, 4)).is_none());
        s.deinit();
    }

    #[test]
    fn pin_wrap_maximum_distance_returns_none() {
        let mut s = init(10, 3);
        let start = s.pin(active(5, 0)).unwrap();
        assert!(s.pin_right_wrap(start, usize::MAX).is_none());
        assert!(s.pin_left_wrap(start, usize::MAX).is_none());
        s.deinit();
    }

    #[test]
    fn pin_clamp_uses_page_width() {
        let mut s = two_widths(2, 4);
        let narrow = Pin::at(s.first().unwrap(), 0, 0);
        assert_eq!(s.pin_right_clamp(narrow, 99).x, 1);
        let wide = Pin::at(s.last().unwrap(), 3, 0);
        assert_eq!(s.pin_right_clamp(wide, 99).x, 3);
        assert_eq!(s.pin_left_clamp(wide, 99).x, 0);
        s.deinit();
    }

    #[test]
    fn pin_between_and_before() {
        let mut s = two_widths(2, 4);
        let a = Pin::at(s.first().unwrap(), 0, 0);
        let mid = Pin::at(s.first().unwrap(), 1, 1);
        let b = Pin::at(s.last().unwrap(), 0, 0);
        assert!(s.pin_before(a, mid));
        assert!(s.pin_before(mid, b));
        assert!(!s.pin_before(b, a));
        assert!(s.pin_is_between(mid, a, b));
        assert!(s.pin_is_between(b, a, b));
        s.deinit();
    }

    #[test]
    fn scroll_row_cache_fast_path_down_and_up() {
        let mut s = init(10, 3);
        s.grow_rows(50).unwrap();
        s.scroll(Scroll::Row(10));
        assert_eq!(s.scrollbar().offset, 10);
        s.scroll(Scroll::Row(20));
        assert_eq!(s.scrollbar().offset, 20);
        assert_eq!(s.viewport(), Viewport::Pin);
        s.scroll(Scroll::Row(5));
        assert_eq!(s.scrollbar().offset, 5);
        s.deinit();
    }

    #[test]
    fn scroll_row_then_delta_row() {
        let mut s = init(10, 3);
        s.grow_rows(50).unwrap();
        s.scroll(Scroll::Row(10));
        s.scroll(Scroll::DeltaRow(-3));
        assert_eq!(s.scrollbar().offset, 7);
        s.scroll(Scroll::DeltaRow(5));
        assert_eq!(s.scrollbar().offset, 12);
        s.deinit();
    }

    #[test]
    fn scroll_delta_back_without_space_preserves_active() {
        let mut s = PageList::init(Options {
            cols: 10,
            rows: 3,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap();
        s.grow_rows(100).unwrap();
        s.scroll(Scroll::DeltaRow(-1));
        assert_eq!(s.viewport(), Viewport::Active);
        s.deinit();
    }

    #[test]
    fn resize_cols_round_trip_preserves_prefix() {
        let mut s = init(10, 3);
        for y in 0..3 {
            for x in 0..10 {
                let pin = s.pin(active(x, y)).unwrap();
                set_cell(&mut s, pin, 'a' as u32 + u32::from(x));
            }
        }
        s.resize(Resize::cols(5)).unwrap();
        s.resize(Resize::cols(10)).unwrap();
        assert_eq!(s.cols, 10);
        for y in 0..3 {
            for x in 0..5 {
                let pin = s.pin(active(x, y)).unwrap();
                assert_eq!(cell_cp(&mut s, pin), 'a' as u32 + u32::from(x));
            }
            for x in 5..10 {
                let pin = s.pin(active(x, y)).unwrap();
                assert_eq!(cell_cp(&mut s, pin), 0);
            }
        }
        s.deinit();
    }

    #[test]
    fn resize_more_cols_forces_fewer_rows_per_page() {
        let mut s = init(10, 5);
        let rows_before = s.total_rows;
        s.resize(Resize::cols(600)).unwrap();
        assert_eq!(s.cols, 600);
        assert_eq!(s.total_rows, rows_before);
        let mut current = s.first();
        while let Some(id) = current {
            assert_eq!(s.node_cols(id), 600);
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn resize_more_rows_and_less_cols() {
        let mut s = init(10, 3);
        s.resize(Resize {
            cols: Some(5),
            rows: Some(8),
            reflow: false,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!((s.cols, s.rows), (5, 8));
        assert_eq!(s.total_rows, 8);
        s.deinit();
    }

    #[test]
    fn split_single_row_page_returns_out_of_space() {
        let mut s = init(10, 1);
        let pin = s.pin(active(0, 0)).unwrap();
        assert_eq!(s.split(pin), Err(SplitError::OutOfSpace));
        s.deinit();
    }

    #[test]
    fn split_at_last_row() {
        let mut s = init(10, 5);
        let node = s.first().unwrap();
        let pin = s.pin(active(0, 4)).unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.node_rows(node), 4);
        assert_eq!(s.node_rows(s.last().unwrap()), 1);
        s.deinit();
    }

    #[test]
    fn split_last_page_makes_new_page_last_already() {
        let mut s = init(10, 6);
        let pin = s.pin(active(0, 3)).unwrap();
        s.split(pin).unwrap();
        assert_eq!(s.node_rows(s.last().unwrap()), 3);
        s.deinit();
    }

    #[test]
    fn allocation_compress_skips_top_viewport() {
        let mut s = init(20, 3);
        s.grow_rows(4000).unwrap();
        s.scroll(Scroll::Top);
        {
            let mut allocation = s.allocate_page(initial_capacity(20)).unwrap();
            {
                let page = allocation.page();
                page.size.rows = 3;
                page.size.cols = 20;
            }
            allocation
                .finalize(
                    AllocationLocation::Prepend,
                    FinalizeOptions { compress: true },
                )
                .unwrap();
        }
        assert_eq!(s.node(s.first().unwrap()).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn reset_clears_grow_hints() {
        let mut s = init(10, 3);
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
        s.grow().unwrap();
        assert!(s.grow_hint().is_some());
        s.reset();
        assert!(s.grow_hints.iter().all(|h| h.is_none()));
        assert_eq!(s.grow_hint_next, 0);
        s.deinit();
    }

    #[test]
    fn compact_then_clone_and_reset() {
        let mut s = init(10, 4);
        let compacted = s.compact(s.first().unwrap()).unwrap();
        if compacted.is_some() {
            let mut cloned = s
                .clone(Clone {
                    top: screen(0, 0),
                    bot: None,
                    tracked_pins: None,
                })
                .unwrap();
            assert_eq!(cloned.total_rows, 4);
            cloned.deinit();
            s.reset();
            assert_eq!(s.total_rows, 4);
        }
        s.deinit();
    }

    #[test]
    fn reset_clears_history_and_keeps_per_page_count() {
        let mut s = init(50, 100);
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        s.reset();
        assert_eq!(s.total_rows, 100);
        assert!(s.total_pages() >= 1);
        assert!(s.first().is_some());
        s.deinit();
    }

    #[test]
    fn chunk_overlap_requires_a_shared_row() {
        let chunk = Chunk {
            node: NodeId(0),
            start: 1,
            end: 4,
        };
        assert!(!chunk.overlaps(&Chunk {
            start: 2,
            end: 2,
            ..chunk
        }));
        assert!(!chunk.overlaps(&Chunk {
            start: 4,
            end: 6,
            ..chunk
        }));
        assert!(chunk.overlaps(&Chunk {
            start: 3,
            end: 6,
            ..chunk
        }));
        assert!(!chunk.overlaps(&Chunk {
            node: NodeId(1),
            ..chunk
        }));
    }

    #[test]
    fn clone_remap_pin_at_chunk_end() {
        let mut s = init(4, 4);
        s.grow_rows(12).unwrap();
        let pin = s.pin(screen(0, 5)).unwrap();
        let tracked = s.track_pin(pin);
        let mut remap = TrackedPinsRemap::new();
        let mut cloned = s
            .clone(Clone {
                top: screen(0, 0),
                bot: None,
                tracked_pins: Some(&mut remap),
            })
            .unwrap();
        assert!(remap.contains_key(&tracked));
        let new_pin = cloned.pin_get(remap[&tracked]);
        assert_eq!(
            cloned.point_from_pin(Tag::Screen, new_pin),
            Some(screen(0, 5))
        );
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn preserved_page_does_not_restore_compressed_on_borrow_error_path() {
        let mut s = init(20, 3);
        s.grow_rows(6000).unwrap();
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        let stats = s.memory_stats();
        let preserved = s.page_preserving_state(first).unwrap();
        assert_eq!(s.memory_stats(), stats);
        assert_eq!(s.node(first).storage(), Storage::Compressed);
        preserved.deinit();
        assert_eq!(s.node(first).storage(), Storage::Compressed);
        s.deinit();
    }
}

#[cfg(test)]
mod stage11_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn init_opts(opts: Options) -> PageList {
        PageList::init(opts).unwrap()
    }

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn screen(x: CellCountInt, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    fn set_cell(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            *rac.cell = PageCell::init(cp);
        }
    }

    fn fill_rows(list: &mut PageList, cp: u32) {
        let cols = list.cols;
        let rows = list.rows;
        for y in 0..rows {
            for x in 0..cols {
                let pin = list.pin(active(x, u32::from(y))).expect("invalid cell");
                set_cell(list, pin, cp);
            }
        }
    }

    #[test]
    fn resize_reflow_from_max_cols_to_narrow() {
        let mut s = init_opts(Options {
            cols: u16::MAX,
            rows: 1,
            max_size: Some(0),
            max_lines: None,
        });
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 2);
        s.assert_integrity();
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_no_wrapped_rows() {
        let mut s = init(5, 3);
        fill_rows(&mut s, 'A' as u32);
        s.resize(Resize {
            cols: Some(10),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 10);
        assert_eq!(s.total_rows(), 3);

        let mut it = s.row_iterator(Direction::RightDown, screen(0, 0), None);
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            let cells = unsafe { s.page(row.node).get_cells(rac.row) };
            assert_eq!(cells.len(), 10);
            assert_eq!(cells[0].codepoint(), 'A' as u32);
            let _ = rac;
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_wrapped_rows() {
        let mut s = init(2, 4);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..4 {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    if y % 2 == 0 {
                        (*rac.row).set_wrap(true);
                    } else {
                        (*rac.row).set_wrap_continuation(true);
                    }
                    for x in 0..2 {
                        let rac = page.get_row_and_cell(x, y);
                        *rac.cell = PageCell::init('A' as u32);
                    }
                }
            }
        }
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 4);
        assert_eq!(s.total_rows(), 4);
        let cell = s.get_cell(active(0, 0)).unwrap();
        assert_eq!(cell.screen_point(&s), screen(0, 0));

        let mut it = s.row_iterator(Direction::RightDown, screen(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert!(!unsafe { (*rac.row).wrap() });
        assert_eq!(cells.len(), 4);
        assert_eq!(cells[0].codepoint(), 'A' as u32);
        assert_eq!(cells[2].codepoint(), 'A' as u32);
        s.deinit();
    }

    #[test]
    fn resize_reflow_invalidates_viewport_offset_cache() {
        let mut s = init(2, 4);
        s.grow_rows(20).unwrap();
        {
            let page = s.page(s.last().unwrap());
            for y in 0..4 {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    if y % 2 == 0 {
                        (*rac.row).set_wrap(true);
                    } else {
                        (*rac.row).set_wrap_continuation(true);
                    }
                    for x in 0..2 {
                        let rac = page.get_row_and_cell(x, y);
                        *rac.cell = PageCell::init('A' as u32);
                    }
                }
            }
        }

        let pin_y = 10usize;
        s.scroll(Scroll::Pin(s.pin(screen(0, pin_y as u32)).unwrap()));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert_eq!(
            s.scrollbar(),
            Scrollbar {
                total: s.total_rows,
                offset: pin_y,
                len: usize::from(s.rows)
            }
        );

        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 4);
        assert_eq!(
            s.scrollbar(),
            Scrollbar {
                total: s.total_rows,
                offset: 5,
                len: usize::from(s.rows)
            }
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_creates_multiple_pages() {
        let cap = {
            let mut current: CellCountInt = 100;
            loop {
                let cap = STD_CAPACITY
                    .adjust(page::Adjustment {
                        cols: Some(current),
                    })
                    .unwrap();
                if cap.rows < 100 {
                    break cap;
                }
                current += 100;
            }
        };

        let mut s = init(cap.cols, cap.rows);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..cap.rows {
                let rac = page.get_row_and_cell(0, usize::from(y));
                unsafe {
                    if y % 2 == 0 {
                        (*rac.row).set_wrap(true);
                    } else {
                        (*rac.row).set_wrap_continuation(true);
                    }
                    let rac = page.get_row_and_cell(0, usize::from(y));
                    *rac.cell = PageCell::init('A' as u32);
                }
            }
        }

        let newcap = cap
            .adjust(page::Adjustment {
                cols: Some(cap.cols + 100),
            })
            .unwrap();
        assert!(newcap.rows < cap.rows);
        s.resize(Resize {
            cols: Some(newcap.cols),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, newcap.cols);
        assert_eq!(s.total_rows, usize::from(cap.rows));

        let mut count = 0;
        for id in s.live_nodes() {
            count += 1;
            assert_eq!(s.node_capacity(id).cols, newcap.cols);
            assert_eq!(s.node_capacity(id).rows, newcap.rows);
        }
        assert!(count > 1);
        s.deinit();
    }

    fn two_page_wrap(cols: CellCountInt, rows: CellCountInt, extra: usize) -> PageList {
        let mut s = init(cols, rows);
        assert_eq!(s.total_pages(), 1);
        {
            let first = s.first().unwrap();
            while s.node_rows(first) < usize::from(s.node_capacity(first).rows) {
                s.grow().unwrap();
            }
        }
        s.grow_rows(extra).unwrap();
        assert_eq!(s.total_pages(), 2);

        let first = s.first().unwrap();
        let y = s.node_rows(first) - 1;
        {
            let page = s.page(first);
            let rac = page.get_row_and_cell(0, y);
            unsafe { (*rac.row).set_wrap(true) };
            for x in 0..usize::from(cols) {
                let rac = page.get_row_and_cell(x, y);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        let second = s.last().unwrap();
        {
            let page = s.page(second);
            let rac = page.get_row_and_cell(0, 0);
            unsafe { (*rac.row).set_wrap_continuation(true) };
            for x in 0..usize::from(cols) {
                let rac = page.get_row_and_cell(x, 0);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        s
    }

    #[test]
    fn resize_reflow_more_cols_wrap_across_page_boundary() {
        let mut s = two_page_wrap(2, 10, 1);
        let end_rows = s.total_rows - 1;
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 4);
        assert_eq!(s.total_rows, end_rows);

        let p = s.pin(active(0, 8)).unwrap();
        let rac = s.pin_row_and_cell(p);
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p.node).get_cells(rac.row) };
        for cell in &cells[..4] {
            assert!(!cell.has_text());
        }

        let p = s.pin(active(0, 9)).unwrap();
        let rac = s.pin_row_and_cell(p);
        let cells = unsafe { s.page(p.node).get_cells(rac.row) };
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        assert_eq!(cells[0].codepoint(), 0);
        assert_eq!(cells[1].codepoint(), 1);
        assert_eq!(cells[2].codepoint(), 0);
        assert_eq!(cells[3].codepoint(), 1);
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_wrap_across_page_boundary_cursor_second_page() {
        let mut s = two_page_wrap(2, 10, 1);
        let p = s.track_pin(s.pin(active(1, 9)).unwrap());
        assert_eq!(s.pin_get(p).node, s.last().unwrap());
        let end_rows = s.total_rows - 1;
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows, end_rows);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(3, 9))
        );

        let p2 = s.pin(active(0, 9)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(!unsafe { (*rac.row).wrap() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 0);
        assert_eq!(cells[1].codepoint(), 1);
        assert_eq!(cells[2].codepoint(), 0);
        assert_eq!(cells[3].codepoint(), 1);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wrap_across_page_boundary_cursor_second_page() {
        let mut s = two_page_wrap(5, 10, 5);
        let p = s.track_pin(s.pin(active(2, 5)).unwrap());
        assert_eq!(s.pin_get(p).node, s.last().unwrap());
        assert_eq!(s.pin_get(p).y, 0);

        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            cursor: Some(ResizeCursor {
                x: 2,
                y: 5,
                pin: None,
            }),
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 4);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(3, 5))
        );

        let p2 = s.pin(active(0, 3)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        for cell in &cells[..4] {
            assert!(!cell.has_text());
        }

        let p2 = s.pin(active(0, 4)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 0);
        assert_eq!(cells[1].codepoint(), 1);
        assert_eq!(cells[2].codepoint(), 2);
        assert_eq!(cells[3].codepoint(), 3);

        let p2 = s.pin(active(0, 5)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(unsafe { (*rac.row).wrap() });
        assert!(unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 4);
        assert_eq!(cells[1].codepoint(), 0);
        assert_eq!(cells[2].codepoint(), 1);
        assert_eq!(cells[3].codepoint(), 2);

        let p2 = s.pin(active(0, 6)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 3);
        assert_eq!(cells[1].codepoint(), 4);

        let p2 = s.pin(active(0, 7)).unwrap();
        let rac = s.pin_row_and_cell(p2);
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        let cells = unsafe { s.page(p2.node).get_cells(rac.row) };
        for cell in &cells[..4] {
            assert!(!cell.has_text());
        }
        s.deinit();
    }

    fn two_col_wrapped(rows: &[(bool, bool)]) -> PageList {
        let mut s = init(2, 4);
        let page = s.page(s.first().unwrap());
        for (y, (wrap, continuation)) in rows.iter().enumerate() {
            let rac = page.get_row_and_cell(0, y);
            unsafe {
                (*rac.row).set_wrap(*wrap);
                (*rac.row).set_wrap_continuation(*continuation);
            }
            for x in 0..2 {
                let rac = page.get_row_and_cell(x, y);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        s
    }

    #[test]
    fn resize_reflow_more_cols_cursor_in_wrapped_row() {
        let mut s = two_col_wrapped(&[(true, false), (false, true)]);
        let p = s.track_pin(s.pin(active(1, 1)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 4);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(3, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_cursor_in_not_wrapped_row() {
        let mut s = two_col_wrapped(&[(true, false), (false, true)]);
        let p = s.track_pin(s.pin(active(1, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(1, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_cursor_in_wrapped_row_not_unwrapped() {
        let mut s = init(2, 4);
        {
            let page = s.page(s.first().unwrap());
            let rows = [(true, false), (true, true), (false, true)];
            for (y, (wrap, continuation)) in rows.iter().enumerate() {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    (*rac.row).set_wrap(*wrap);
                    (*rac.row).set_wrap_continuation(*continuation);
                }
                for x in 0..2 {
                    let rac = page.get_row_and_cell(x, y);
                    unsafe { *rac.cell = PageCell::init(x as u32) };
                }
            }
        }
        let p = s.track_pin(s.pin(active(1, 2)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(1, 1))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_preserves_semantic_prompt() {
        let mut s = init(2, 4);
        {
            let page = s.page(s.first().unwrap());
            let rac = page.get_row_and_cell(0, 1);
            unsafe { (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt) };
        }
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 4);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::Prompt
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_unwrap_wide_spacer_head() {
        let mut s = init(2, 2);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
                let rac = page.get_row_and_cell(0, 1);
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(1, 1);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        let rac0 = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac0.cell).codepoint() }, 'x' as u32);
        assert_eq!(unsafe { (*rac0.cell).wide() }, page::Wide::Narrow);
        assert!(!unsafe { (*rac0.row).wrap() });
        let rac1 = page.get_row_and_cell(1, 0);
        assert_eq!(unsafe { (*rac1.cell).codepoint() }, 0x3F3F);
        assert_eq!(unsafe { (*rac1.cell).wide() }, page::Wide::Wide);
        let rac2 = page.get_row_and_cell(2, 0);
        assert_eq!(unsafe { (*rac2.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac2.cell).wide() }, page::Wide::SpacerTail);
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_unwrap_wide_spacer_head_across_two_rows() {
        let mut s = init(2, 3);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(0, 1);
                (*rac.row).set_wrap_continuation(true);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 1);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
                let rac = page.get_row_and_cell(0, 2);
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(1, 2);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 3);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'x' as u32);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(3, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerHead);
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x3F3F);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        let rac = page.get_row_and_cell(1, 1);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_unwrap_still_requires_wide_spacer_head() {
        let mut s = init(2, 2);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(0, 1);
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(1, 1);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'x' as u32);
        let rac = page.get_row_and_cell(2, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerHead);
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x3F3F);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_preserves_semantic_prompt() {
        let mut s = init(4, 4);
        {
            let page = s.page(s.first().unwrap());
            let rac = page.get_row_and_cell(0, 1);
            unsafe { (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt) };
            for x in 0..4 {
                let rac = page.get_row_and_cell(x, 1);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 2);
        assert_eq!(s.total_rows(), 4);

        let pin = s.pin(active(0, 1)).unwrap();
        let rac = s.pin_row_and_cell(pin);
        assert!(unsafe { (*rac.row).wrap() });
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::Prompt
        );
        let pin = s.pin(active(0, 2)).unwrap();
        let rac = s.pin_row_and_cell(pin);
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::PromptContinuation
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_semantic_prompt_marks() {
        struct Source {
            text: &'static [u8],
            mark: page::SemanticPrompt,
            wrap: bool,
        }
        struct Case {
            cols: CellCountInt,
            new_cols: CellCountInt,
            rows: Vec<Source>,
            marks: Vec<page::SemanticPrompt>,
        }
        let cases = vec![
            Case {
                cols: 4,
                new_cols: 2,
                rows: vec![Source {
                    text: b"abcd",
                    mark: page::SemanticPrompt::Prompt,
                    wrap: false,
                }],
                marks: vec![
                    page::SemanticPrompt::Prompt,
                    page::SemanticPrompt::PromptContinuation,
                ],
            },
            Case {
                cols: 4,
                new_cols: 2,
                rows: vec![
                    Source {
                        text: b"abcd",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: true,
                    },
                    Source {
                        text: b"ef",
                        mark: page::SemanticPrompt::PromptContinuation,
                        wrap: false,
                    },
                ],
                marks: vec![
                    page::SemanticPrompt::Prompt,
                    page::SemanticPrompt::PromptContinuation,
                    page::SemanticPrompt::PromptContinuation,
                ],
            },
            Case {
                cols: 2,
                new_cols: 4,
                rows: vec![
                    Source {
                        text: b"ab",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: true,
                    },
                    Source {
                        text: b"cd",
                        mark: page::SemanticPrompt::PromptContinuation,
                        wrap: false,
                    },
                ],
                marks: vec![page::SemanticPrompt::Prompt, page::SemanticPrompt::None],
            },
            Case {
                cols: 3,
                new_cols: 4,
                rows: vec![
                    Source {
                        text: b"abc",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: true,
                    },
                    Source {
                        text: b"def",
                        mark: page::SemanticPrompt::PromptContinuation,
                        wrap: false,
                    },
                ],
                marks: vec![
                    page::SemanticPrompt::Prompt,
                    page::SemanticPrompt::PromptContinuation,
                ],
            },
            Case {
                cols: 2,
                new_cols: 4,
                rows: vec![
                    Source {
                        text: b"ab",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: true,
                    },
                    Source {
                        text: b"cd",
                        mark: page::SemanticPrompt::PromptContinuation,
                        wrap: false,
                    },
                    Source {
                        text: b"ef",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: true,
                    },
                    Source {
                        text: b"gh",
                        mark: page::SemanticPrompt::PromptContinuation,
                        wrap: false,
                    },
                ],
                marks: vec![
                    page::SemanticPrompt::Prompt,
                    page::SemanticPrompt::Prompt,
                    page::SemanticPrompt::None,
                ],
            },
            Case {
                cols: 4,
                new_cols: 2,
                rows: vec![
                    Source {
                        text: b"abcd",
                        mark: page::SemanticPrompt::None,
                        wrap: false,
                    },
                    Source {
                        text: b"ef",
                        mark: page::SemanticPrompt::Prompt,
                        wrap: false,
                    },
                ],
                marks: vec![
                    page::SemanticPrompt::None,
                    page::SemanticPrompt::None,
                    page::SemanticPrompt::Prompt,
                ],
            },
        ];

        for case in cases {
            let mut s = init(case.cols, 4);
            {
                let page = s.page(s.first().unwrap());
                for (y, src) in case.rows.iter().enumerate() {
                    let row = page.get_row(y);
                    unsafe {
                        (*row).set_semantic_prompt(src.mark);
                        (*row).set_wrap(src.wrap);
                        (*row).set_wrap_continuation(y > 0 && case.rows[y - 1].wrap);
                    }
                    for (x, c) in src.text.iter().enumerate() {
                        let rac = page.get_row_and_cell(x, y);
                        unsafe { *rac.cell = PageCell::init(u32::from(*c)) };
                    }
                }
            }
            s.resize(Resize {
                cols: Some(case.new_cols),
                reflow: true,
                ..Resize::default()
            })
            .unwrap();
            for (y, mark) in case.marks.iter().enumerate() {
                let pin = s.pin(screen(0, y as u32)).unwrap();
                let rac = s.pin_row_and_cell(pin);
                assert_eq!(unsafe { (*rac.row).semantic_prompt() }, *mark, "row {y}");
            }
            s.deinit();
        }
    }

    #[test]
    fn resize_reflow_less_cols_first_line_prompt() {
        let mut s = init(4, 4);
        {
            let page = s.page(s.first().unwrap());
            let rac = page.get_row_and_cell(0, 0);
            unsafe { (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt) };
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::Prompt
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wrap_preserves_semantic_prompt() {
        let mut s = init(4, 4);
        {
            let page = s.page(s.first().unwrap());
            let rac = page.get_row_and_cell(0, 0);
            unsafe { (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt) };
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 2);
        assert_eq!(s.total_rows(), 4);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::Prompt
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_no_wrapped_rows() {
        let mut s = init(10, 3);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..3 {
                for x in 0..4 {
                    let rac = page.get_row_and_cell(x, y);
                    unsafe { *rac.cell = PageCell::init(x as u32) };
                }
            }
        }
        s.resize(Resize {
            cols: Some(5),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 3);
        let mut it = s.row_iterator(Direction::RightDown, screen(0, 0), None);
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            let cells = unsafe { s.page(row.node).get_cells(rac.row) };
            assert_eq!(cells.len(), 5);
            for (x, cell) in cells.iter().take(4).enumerate() {
                assert_eq!(cell.codepoint(), x as u32);
            }
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wrapped_rows() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..2 {
                for x in 0..4 {
                    let rac = page.get_row_and_cell(x, y);
                    unsafe { *rac.cell = PageCell::init(x as u32) };
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 4);
        let cell = s.get_cell(active(0, 0)).unwrap();
        assert_eq!(cell.screen_point(&s), screen(0, 2));

        let mut it = s.row_iterator(Direction::RightDown, screen(0, 0), None);
        let expected = [(true, 0), (false, 2), (true, 0), (false, 2)];
        for (wrap, first) in expected {
            let row = it.next(&s).unwrap();
            let rac = s.pin_row_and_cell(row);
            let cells = unsafe { s.page(row.node).get_cells(rac.row) };
            assert_eq!(unsafe { (*rac.row).wrap() }, wrap);
            assert_eq!(cells.len(), 2);
            assert_eq!(cells[0].codepoint(), first);
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wrapped_rows_with_graphemes() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..2 {
                for x in 0..4 {
                    let rac = page.get_row_and_cell(x, y);
                    unsafe { *rac.cell = PageCell::init(x as u32) };
                }
                let rac = page.get_row_and_cell(2, y);
                unsafe { page.append_grapheme(rac.row, rac.cell, 'A' as u32) }.unwrap();
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 4);
        let cell = s.get_cell(active(0, 0)).unwrap();
        assert_eq!(cell.screen_point(&s), screen(0, 2));

        let page_ptr = s.page(s.first().unwrap()) as *const Page;
        let mut it = s.row_iterator(Direction::RightDown, screen(0, 0), None);
        for _ in 0..2 {
            let row = it.next(&s).unwrap();
            let rac = s.pin_row_and_cell(row);
            assert!(unsafe { (*rac.row).wrap() });
            let row = it.next(&s).unwrap();
            let rac = s.pin_row_and_cell(row);
            assert!(unsafe { (*rac.row).grapheme() });
            let cells = unsafe { (*page_ptr).get_cells(rac.row) };
            assert_eq!(cells[0].codepoint(), 2);
            let cps = unsafe { (*page_ptr).lookup_grapheme(rac.cell) }.unwrap();
            assert_eq!(cps, &['A' as u32]);
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_cursor_in_wrapped_row() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..2 {
                for x in 0..4 {
                    let rac = page.get_row_and_cell(x, y);
                    unsafe { *rac.cell = PageCell::init(x as u32) };
                }
            }
        }
        let p = s.track_pin(s.pin(active(2, 1)).unwrap());
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(0, 1))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wraps_spacer_head() {
        let mut s = init(4, 3);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(2, 0);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(3, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
                let rac = page.get_row_and_cell(0, 1);
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(1, 1);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 3);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'x' as u32);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x3F3F);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        let rac = page.get_row_and_cell(1, 1);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        s.deinit();
    }

    fn fill_two_cols(s: &mut PageList) {
        let rows = s.rows;
        let page = s.page(s.first().unwrap());
        for y in 0..rows {
            for x in 0..2 {
                let rac = page.get_row_and_cell(x, usize::from(y));
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
    }

    fn fill_all_cols(s: &mut PageList) {
        let cols = s.cols;
        let rows = s.rows;
        let page = s.page(s.first().unwrap());
        for y in 0..rows {
            for x in 0..cols {
                let rac = page.get_row_and_cell(usize::from(x), usize::from(y));
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
    }

    #[test]
    fn resize_reflow_less_cols_cursor_goes_to_scrollback() {
        let mut s = init(4, 2);
        fill_all_cols(&mut s);
        let p = s.track_pin(s.pin(active(2, 0)).unwrap());
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert!(s.point_from_pin(Tag::Active, s.pin_get(p)).is_none());
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_cursor_in_unchanged_row() {
        let mut s = init(4, 2);
        fill_two_cols(&mut s);
        let p = s.track_pin(s.pin(active(1, 0)).unwrap());
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(1, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_cursor_in_blank_cell() {
        let mut s = init(6, 2);
        fill_two_cols(&mut s);
        let p = s.track_pin(s.pin(active(2, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(2, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_cursor_in_final_blank_cell() {
        let mut s = init(6, 2);
        fill_two_cols(&mut s);
        let p = s.track_pin(s.pin(active(3, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(3, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_pin_in_blank_cells_after_line_break() {
        struct Case {
            first: &'static [u8],
            wrap: bool,
            pin_x: CellCountInt,
            cols: CellCountInt,
            expected: Coordinate,
        }
        let cases = [
            Case {
                first: b"abc",
                wrap: false,
                pin_x: 5,
                cols: 8,
                expected: Coordinate { x: 5, y: 1 },
            },
            Case {
                first: b"abcdef",
                wrap: true,
                pin_x: 3,
                cols: 8,
                expected: Coordinate { x: 7, y: 0 },
            },
            Case {
                first: b"abcdef",
                wrap: true,
                pin_x: 2,
                cols: 3,
                expected: Coordinate { x: 2, y: 2 },
            },
        ];
        for case in cases {
            let mut s = init(6, 4);
            {
                let page = s.page(s.first().unwrap());
                unsafe { (*page.get_row(0)).set_wrap(case.wrap) };
                for (x, cp) in case.first.iter().enumerate() {
                    let rac = page.get_row_and_cell(x, 0);
                    unsafe { *rac.cell = PageCell::init(u32::from(*cp)) };
                }
                let rac = page.get_row_and_cell(0, 1);
                unsafe {
                    (*rac.row).set_wrap_continuation(case.wrap);
                    *rac.cell = PageCell::init('g' as u32);
                }
            }
            let p = s.track_pin(s.pin(active(case.pin_x, 1)).unwrap());
            s.resize(Resize {
                cols: Some(case.cols),
                reflow: true,
                ..Resize::default()
            })
            .unwrap();
            assert_eq!(
                s.point_from_pin(Tag::Active, s.pin_get(p)),
                Some(Point::Active(case.expected))
            );
            let rac = s.pin_row_and_cell(s.pin_get(p));
            assert!(unsafe { (*rac.cell).is_empty() });
            s.deinit();
        }
    }

    #[test]
    fn resize_reflow_less_cols_cursor_in_wrapped_blank_cell() {
        let mut s = init(6, 2);
        fill_two_cols(&mut s);
        let p = s.track_pin(s.pin(active(5, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(3, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_blank_lines() {
        let mut s = init(4, 3);
        {
            let page = s.page(s.first().unwrap());
            for x in 0..4 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 3);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(unsafe { (*rac.row).wrap() });
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 0);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(!unsafe { (*rac.row).wrap() });
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 2);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_blank_lines_between() {
        let mut s = init(4, 3);
        {
            let page = s.page(s.first().unwrap());
            for x in 0..4 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe { *rac.cell = PageCell::init(x as u32) };
                let rac = page.get_row_and_cell(x, 2);
                unsafe { *rac.cell = PageCell::init(x as u32) };
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 5);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(!unsafe { (*rac.row).wrap() });
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(unsafe { (*rac.row).wrap() });
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 0);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(!unsafe { (*rac.row).wrap() });
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 2);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_blank_lines_between_no_scrollback() {
        let mut s = init(5, 3);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                *rac.cell = PageCell::init('A' as u32);
                let rac = page.get_row_and_cell(0, 2);
                *rac.cell = PageCell::init('C' as u32);
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 3);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert!(!unsafe { (*rac.row).wrap() });
        assert_eq!(cells[0].codepoint(), 'A' as u32);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert_eq!(cells[0].codepoint(), 0);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        let cells = unsafe { s.page(row.node).get_cells(rac.row) };
        assert!(!unsafe { (*rac.row).wrap() });
        assert_eq!(cells[0].codepoint(), 'C' as u32);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_cursor_not_on_last_line_preserves_location() {
        let mut s = PageList::init(Options {
            cols: 5,
            rows: 5,
            max_size: Some(1),
            max_lines: None,
        })
        .unwrap();
        fill_two_cols(&mut s);
        s.grow_rows(5).unwrap();
        assert_eq!(s.total_rows, 10);
        let p = s.track_pin(s.pin(active(0, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            cursor: Some(ResizeCursor {
                x: 1,
                y: 1,
                pin: None,
            }),
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows, 10);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(0, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_no_scrollback_pull_blank_active() {
        let mut s = PageList::init(Options {
            cols: 5,
            rows: 5,
            max_size: Some(1),
            max_lines: None,
        })
        .unwrap();
        fill_two_cols(&mut s);
        s.grow_rows(5).unwrap();
        assert_eq!(s.total_rows, 10);
        let p = s.track_pin(s.pin(active(0, 0)).unwrap());
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            pull_scrollback: false,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows, 10);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(p)),
            Some(active(0, 0))
        );
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_copy_style() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            let mut style = style::Style::default();
            style.set_bold(true);
            let style_id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            for x in 0..3 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    *rac.cell = PageCell::init(x as u32);
                    (*rac.cell).set_style_id(style_id);
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            let page = s.page(row.node) as *const Page;
            let cells = unsafe { (*page).get_cells(rac.row) };
            assert_ne!(cells[0].style_id(), 0);
            let st = unsafe { *(*page).styles.get((*page).memory, cells[0].style_id()) };
            assert!(st.bold());
            assert!(unsafe { (*rac.row).styled() });
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_eliminates_wide_char() {
        let mut s = init(2, 1);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(1),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 1);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Narrow);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wraps_wide_char() {
        let mut s = init(3, 1);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                *rac.cell = PageCell::init('x' as u32);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0x3F3F);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(2, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'x' as u32);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(1, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerHead);
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x3F3F);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        let rac = page.get_row_and_cell(1, 1);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        s.deinit();
    }

    fn fill_wide_pairs(s: &mut PageList) {
        let page = s.page(s.first().unwrap());
        for i in 0..4 {
            let rac = page.get_row_and_cell(i * 2, 0);
            unsafe {
                *rac.cell = PageCell::init(0x4E00 + i as u32);
                (*rac.cell).set_wide(page::Wide::Wide);
                let rac = page.get_row_and_cell(i * 2 + 1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
    }

    #[test]
    fn resize_reflow_less_cols_wide_char_bulk_run() {
        let mut s = init(8, 1);
        fill_wide_pairs(&mut s);
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        for i in 0..4 {
            let y = i / 2;
            let x = (i % 2) * 2;
            let rac = page.get_row_and_cell(x, y);
            assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x4E00 + i as u32);
            assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
            let rac = page.get_row_and_cell(x + 1, y);
            assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        }
        let rac = page.get_row_and_cell(0, 0);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(0, 1);
        assert!(unsafe { (*rac.row).wrap_continuation() });
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wide_char_bulk_run_odd_cols_spacer_head() {
        let mut s = init(8, 1);
        fill_wide_pairs(&mut s);
        s.resize(Resize {
            cols: Some(5),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        for i in 0..4 {
            let y = i / 2;
            let x = (i % 2) * 2;
            let rac = page.get_row_and_cell(x, y);
            assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x4E00 + i as u32);
            let rac = page.get_row_and_cell(x + 1, y);
            assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        }
        let rac = page.get_row_and_cell(4, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerHead);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(4, 1);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Narrow);
        assert!(unsafe { (*rac.row).wrap_continuation() });
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wide_char_bulk_run_mixed_narrow_round_trip() {
        let shape = [
            (0x4E00u32, page::Wide::Wide),
            (0, page::Wide::SpacerTail),
            ('x' as u32, page::Wide::Narrow),
            (0x4E01, page::Wide::Wide),
            (0, page::Wide::SpacerTail),
            ('y' as u32, page::Wide::Narrow),
            (0x4E02, page::Wide::Wide),
            (0, page::Wide::SpacerTail),
            ('z' as u32, page::Wide::Narrow),
        ];
        let mut s = init(9, 1);
        {
            let page = s.page(s.first().unwrap());
            for (x, (cp, wide)) in shape.iter().enumerate() {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    *rac.cell = PageCell::init(*cp);
                    (*rac.cell).set_wide(*wide);
                }
            }
        }
        s.resize(Resize {
            cols: Some(6),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        {
            let page = s.page(s.first().unwrap());
            for (x, (cp, wide)) in shape[..6].iter().enumerate() {
                let rac = page.get_row_and_cell(x, 0);
                assert_eq!(unsafe { (*rac.cell).codepoint() }, *cp);
                assert_eq!(unsafe { (*rac.cell).wide() }, *wide);
            }
            for (x, (cp, wide)) in shape[6..].iter().enumerate() {
                let rac = page.get_row_and_cell(x, 1);
                assert_eq!(unsafe { (*rac.cell).codepoint() }, *cp);
                assert_eq!(unsafe { (*rac.cell).wide() }, *wide);
            }
        }
        s.resize(Resize {
            cols: Some(9),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 1);
        let page = s.page(s.first().unwrap());
        for (x, (cp, wide)) in shape.iter().enumerate() {
            let rac = page.get_row_and_cell(x, 0);
            assert_eq!(unsafe { (*rac.cell).codepoint() }, *cp);
            assert_eq!(unsafe { (*rac.cell).wide() }, *wide);
        }
        assert!(!unsafe { (*page.get_row(0)).wrap() });
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wide_char_bulk_run_styled() {
        let mut s = init(8, 1);
        {
            let page = s.page(s.first().unwrap());
            let mut style = style::Style::default();
            style.set_bold(true);
            let style_id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            for i in 0..4 {
                let rac = page.get_row_and_cell(i * 2, 0);
                unsafe {
                    *rac.cell = PageCell::init(0x4E00 + i as u32);
                    (*rac.cell).set_wide(page::Wide::Wide);
                    (*rac.cell).set_style_id(style_id);
                    let rac = page.get_row_and_cell(i * 2 + 1, 0);
                    *rac.cell = PageCell::init(0);
                    (*rac.cell).set_wide(page::Wide::SpacerTail);
                    (*rac.cell).set_style_id(style_id);
                }
            }
        }
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        let page = s.page(s.first().unwrap());
        for y in 0..2 {
            for x in 0..4 {
                let rac = page.get_row_and_cell(x, y);
                let id = unsafe { (*rac.cell).style_id() };
                assert_ne!(id, 0);
                let st = unsafe { *page.styles.get(page.memory, id) };
                assert!(st.bold());
                assert_eq!(
                    unsafe { (*rac.cell).wide() },
                    if x % 2 == 0 {
                        page::Wide::Wide
                    } else {
                        page::Wide::SpacerTail
                    }
                );
            }
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_wide_char_bulk_run_degenerate_spacer_tail_style() {
        let mut s = init(4, 1);
        {
            let page = s.page(s.first().unwrap());
            let mut style = style::Style::default();
            style.set_bold(true);
            let style_id = unsafe { page.styles.add(page.memory, style) }.unwrap();
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                *rac.cell = PageCell::init(0x4E00);
                (*rac.cell).set_wide(page::Wide::Wide);
                (*rac.cell).set_style_id(style_id);
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
                let rac = page.get_row_and_cell(2, 0);
                *rac.cell = PageCell::init('x' as u32);
            }
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 1);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x4E00);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        assert_ne!(unsafe { (*rac.cell).style_id() }, 0);
        let rac = page.get_row_and_cell(1, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerTail);
        assert_eq!(unsafe { (*rac.cell).style_id() }, 0);
        let rac = page.get_row_and_cell(2, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 'x' as u32);
        s.deinit();
    }

    #[test]
    fn resize_reflow_multi_codepoint_grapheme_with_spacer_head() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(0, 0);
                *rac.cell = PageCell::init(0x1F468);
                (*rac.cell).set_wide(page::Wide::Wide);
                page.set_graphemes(
                    rac.row,
                    rac.cell,
                    &[0x200D, 0x1F468, 0x200D, 0x1F466, 0x200D, 0x1F466],
                )
                .unwrap();
                let rac = page.get_row_and_cell(1, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
                let rac = page.get_row_and_cell(2, 0);
                *rac.cell = PageCell::init(0x1F468);
                (*rac.cell).set_wide(page::Wide::Wide);
                page.set_graphemes(
                    rac.row,
                    rac.cell,
                    &[0x200D, 0x1F468, 0x200D, 0x1F466, 0x200D, 0x1F466],
                )
                .unwrap();
                let rac = page.get_row_and_cell(3, 0);
                *rac.cell = PageCell::init(0);
                (*rac.cell).set_wide(page::Wide::SpacerTail);
            }
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x1F468);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        let cps = unsafe { page.lookup_grapheme(rac.cell) }.unwrap();
        assert_eq!(cps, &[0x200D, 0x1F468, 0x200D, 0x1F466, 0x200D, 0x1F466]);
        assert!(unsafe { (*rac.row).wrap() });
        let rac = page.get_row_and_cell(2, 0);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::SpacerHead);
        let rac = page.get_row_and_cell(0, 1);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0x1F468);
        assert_eq!(unsafe { (*rac.cell).wide() }, page::Wide::Wide);
        s.deinit();
    }

    #[test]
    fn resize_reflow_less_cols_copy_kitty_placeholder() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for x in 0..3 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    (*rac.row).set_kitty_virtual_placeholder(true);
                    *rac.cell = PageCell::init(PLACEHOLDER);
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        while let Some(row) = it.next(&s) {
            let rac = s.pin_row_and_cell(row);
            assert!(unsafe { (*rac.row).kitty_virtual_placeholder() });
        }
        s.deinit();
    }

    #[test]
    fn resize_reflow_more_cols_clears_kitty_placeholder() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for x in 0..3 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    (*rac.row).set_kitty_virtual_placeholder(true);
                    *rac.cell = PageCell::init(PLACEHOLDER);
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(unsafe { (*rac.row).kitty_virtual_placeholder() });
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(!unsafe { (*rac.row).kitty_virtual_placeholder() });
        assert!(it.next(&s).is_none());
        s.deinit();
    }

    #[test]
    fn resize_reflow_wrap_moves_kitty_placeholder() {
        let mut s = init(4, 2);
        {
            let page = s.page(s.first().unwrap());
            for x in 2..3 {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    (*rac.row).set_kitty_virtual_placeholder(true);
                    *rac.cell = PageCell::init(PLACEHOLDER);
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.total_rows(), 2);
        let mut it = s.row_iterator(Direction::RightDown, active(0, 0), None);
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(!unsafe { (*rac.row).kitty_virtual_placeholder() });
        let row = it.next(&s).unwrap();
        let rac = s.pin_row_and_cell(row);
        assert!(unsafe { (*rac.row).kitty_virtual_placeholder() });
        s.deinit();
    }

    #[test]
    fn resize_reflow_grapheme_map_capacity_exceeded() {
        let mut s = init(4, 10);
        assert_eq!(s.total_pages(), 1);
        let grapheme_capacity = s.page(s.first().unwrap()).grapheme_capacity();
        let graphemes_per_page = grapheme_capacity / 2 + grapheme_capacity / 4;

        {
            let first = s.first().unwrap();
            while s.node_rows(first) < usize::from(s.node_capacity(first).rows) {
                s.grow().unwrap();
            }
        }
        s.grow_rows(graphemes_per_page).unwrap();
        assert_eq!(s.total_pages(), 2);

        {
            let first = s.first().unwrap();
            let rows = s.node_rows(first);
            let start_row = rows - graphemes_per_page;
            let page = s.page(first);
            for i in 0..graphemes_per_page {
                let rac = page.get_row_and_cell(0, start_row + i);
                unsafe {
                    *rac.cell = PageCell::init('A' as u32);
                    page.append_grapheme(rac.row, rac.cell, 0x0301).unwrap();
                }
            }
        }
        {
            let last = s.last().unwrap();
            let count = graphemes_per_page.min(s.node_rows(last));
            let page = s.page(last);
            for y in 0..count {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    *rac.cell = PageCell::init('B' as u32);
                    page.append_grapheme(rac.row, rac.cell, 0x0302).unwrap();
                }
            }
        }
        s.resize(Resize {
            cols: Some(2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 2);
        s.deinit();
    }

    fn fill_first_page(s: &mut PageList) {
        let first = s.first().unwrap();
        while s.node_rows(first) < usize::from(s.node_capacity(first).rows) {
            s.grow().unwrap();
        }
        s.grow().unwrap();
        assert_eq!(s.total_pages(), 2);
    }

    #[test]
    fn resize_reflow_exceeds_hyperlink_memory_forcing_capacity_increase() {
        let mut s = init(2, 10);
        fill_first_page(&mut s);
        let uri_a = vec![b'a'; page::STRING_BYTES_DEFAULT - 1];
        {
            let first = s.first().unwrap();
            let page = s.page(first);
            let id = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Implicit(0),
                    uri: uri_a,
                })
                .unwrap();
            let rac = page.get_row_and_cell(
                usize::from(page.size.cols) - 1,
                usize::from(page.size.rows) - 1,
            );
            unsafe {
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('X' as u32);
                page.set_hyperlink(rac.row, rac.cell, id).unwrap();
            }
            assert!(matches!(
                page.insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Implicit(1),
                    uri: b"AAAAAAAAAAAAAAAAAAAAAAAAAA".to_vec(),
                }),
                Err(page::InsertHyperlinkError::StringsOutOfMemory)
            ));
        }
        let uri_b = vec![b'a'; page::STRING_BYTES_DEFAULT - 1];
        {
            let last = s.last().unwrap();
            let page = s.page(last);
            let id = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Implicit(1),
                    uri: uri_b,
                })
                .unwrap();
            let rac = page.get_row_and_cell(0, 0);
            unsafe {
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init('X' as u32);
                page.set_hyperlink(rac.row, rac.cell, id).unwrap();
            }
            assert!(matches!(
                page.insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Implicit(2),
                    uri: b"AAAAAAAAAAAAAAAAAAAAAAAAAA".to_vec(),
                }),
                Err(page::InsertHyperlinkError::StringsOutOfMemory)
            ));
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        s.deinit();
    }

    #[test]
    fn resize_reflow_hyperlink_dupe_string_alloc_chunk_rounding() {
        let mut s = init(2, 10);
        fill_first_page(&mut s);
        let uri_a = vec![b'a'; page::STRING_BYTES_DEFAULT - 64];
        let uri_b = vec![b'b'; 33];
        let id_b = vec![b'i'; 31];
        {
            let first = s.first().unwrap();
            let page = s.page(first);
            let id = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Implicit(0),
                    uri: uri_a.clone(),
                })
                .unwrap();
            let rac = page.get_row_and_cell(
                usize::from(page.size.cols) - 1,
                usize::from(page.size.rows) - 1,
            );
            unsafe {
                (*rac.row).set_wrap(true);
                *rac.cell = PageCell::init('A' as u32);
                page.set_hyperlink(rac.row, rac.cell, id).unwrap();
            }
            assert!(matches!(
                page.insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Explicit(id_b.clone()),
                    uri: uri_b.clone(),
                }),
                Err(page::InsertHyperlinkError::StringsOutOfMemory)
            ));
        }
        {
            let last = s.last().unwrap();
            let page = s.page(last);
            let id = page
                .insert_hyperlink(&hyperlink::Hyperlink {
                    id: hyperlink::HyperlinkId::Explicit(id_b.clone()),
                    uri: uri_b.clone(),
                })
                .unwrap();
            let rac = page.get_row_and_cell(0, 0);
            unsafe {
                (*rac.row).set_wrap_continuation(true);
                *rac.cell = PageCell::init('B' as u32);
                page.set_hyperlink(rac.row, rac.cell, id).unwrap();
            }
        }
        s.resize(Resize {
            cols: Some(3),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();

        let mut found = 0;
        for id in s.live_nodes() {
            let page = s.page(id);
            let rows = usize::from(page.size.rows);
            let cols = usize::from(page.size.cols);
            for y in 0..rows {
                for x in 0..cols {
                    let rac = page.get_row_and_cell(x, y);
                    if !unsafe { (*rac.cell).is_hyperlink() } {
                        continue;
                    }
                    found += 1;
                    let link_id = unsafe { page.lookup_hyperlink(rac.cell) }.unwrap();
                    let entry = unsafe { *page.hyperlink_set.get(page.memory, link_id) };
                    let uri = unsafe { entry.uri.slice(page.memory) };
                    match entry.id {
                        hyperlink::PageEntryId::Implicit(_) => assert_eq!(uri, uri_a),
                        hyperlink::PageEntryId::Explicit(slice) => {
                            assert_eq!(uri, uri_b);
                            assert_eq!(unsafe { slice.slice(page.memory) }, id_b);
                        }
                    }
                }
            }
        }
        assert_eq!(found, 2);
        s.deinit();
    }

    #[test]
    fn resize_reflow_exceeds_grapheme_memory_forcing_capacity_increase() {
        let mut s = init(4, 10);
        fill_first_page(&mut s);
        let suffixes = vec!['a' as u32; page::GRAPHEME_MAX_LEN];
        {
            let first = s.first().unwrap();
            let page = s.page(first);
            let y = usize::from(page.size.rows) - 1;
            unsafe { (*page.get_row(y)).set_wrap(true) };
            for x in 0..usize::from(page.size.cols) {
                let rac = page.get_row_and_cell(x, y);
                unsafe {
                    *rac.cell = PageCell::init('X' as u32);
                    page.set_graphemes(rac.row, rac.cell, &suffixes).unwrap();
                }
            }
        }
        {
            let last = s.last().unwrap();
            let page = s.page(last);
            unsafe { (*page.get_row(0)).set_wrap_continuation(true) };
            for x in 0..usize::from(page.size.cols) {
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    *rac.cell = PageCell::init('X' as u32);
                    page.set_graphemes(rac.row, rac.cell, &suffixes).unwrap();
                }
            }
        }
        s.resize(Resize {
            cols: Some(5),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        s.deinit();
    }

    #[test]
    fn resize_reflow_exceeds_style_memory_forcing_capacity_increase() {
        let cols = CellCountInt::from(STD_CAPACITY.styles - 1);
        let mut s = init(cols, 10);
        fill_first_page(&mut s);
        {
            let first = s.first().unwrap();
            let cols = usize::from(s.cols);
            let page = s.page(first);
            for x in 0..cols {
                let mut style = style::Style::default();
                style.set_bg_color(style::Color::rgb(crate::terminal::color::RGB::new(
                    x as u8,
                    (x >> 8) as u8,
                    0,
                )));
                let id = match unsafe { page.styles.add(page.memory, style) } {
                    Ok(id) => id,
                    Err(_) => break,
                };
                let rac = page.get_row_and_cell(x, usize::from(page.size.rows) - 1);
                unsafe {
                    (*rac.row).set_wrap(true);
                    (*rac.row).set_styled(true);
                    *rac.cell = PageCell::init('X' as u32);
                    (*rac.cell).set_style_id(id);
                }
            }
        }
        {
            let last = s.last().unwrap();
            let cols = usize::from(s.cols);
            let page = s.page(last);
            for x in 0..cols {
                let mut style = style::Style::default();
                style.set_fg_color(style::Color::rgb(crate::terminal::color::RGB::new(
                    x as u8,
                    (x >> 8) as u8,
                    0,
                )));
                let id = match unsafe { page.styles.add(page.memory, style) } {
                    Ok(id) => id,
                    Err(_) => break,
                };
                let rac = page.get_row_and_cell(x, 0);
                unsafe {
                    (*rac.row).set_wrap_continuation(true);
                    (*rac.row).set_styled(true);
                    *rac.cell = PageCell::init('X' as u32);
                    (*rac.cell).set_style_id(id);
                }
            }
        }
        s.resize(Resize {
            cols: Some(s.cols * 2),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        s.deinit();
    }

    #[test]
    fn resize_grow_cols_with_unwrap_fixes_viewport_pin() {
        let mut s = init(2, 10);
        s.grow_rows(30).unwrap();
        assert_eq!(s.total_rows, 40);

        for id in s.live_nodes() {
            let rows = s.node_rows(id);
            let page = s.page(id);
            for y in 0..rows {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    if y % 2 == 0 {
                        (*rac.row).set_wrap(true);
                    } else {
                        (*rac.row).set_wrap_continuation(true);
                    }
                    for x in 0..2 {
                        let rac = page.get_row_and_cell(x, y);
                        *rac.cell = PageCell::init('A' as u32);
                    }
                }
            }
        }

        s.scroll(Scroll::Pin(s.pin(screen(0, 28)).unwrap()));
        assert_eq!(s.viewport(), Viewport::Pin);
        assert!(s.get_bottom_right(Tag::Viewport).is_some());

        s.resize(Resize {
            cols: Some(4),
            reflow: true,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.cols, 4);
        assert!(s.total_rows < 40);
        assert!(s.get_bottom_right(Tag::Viewport).is_some());
        s.deinit();
    }
}

#[cfg(test)]
mod stage7_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn grow_cold_pages(s: &mut PageList, count: usize) {
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= count {
                return;
            }
            s.grow().unwrap();
        }
    }

    fn fill_last_page(s: &mut PageList) {
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
    }

    fn set_cell(list: &mut PageList, pin: Pin, cp: u32) {
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            *rac.cell = PageCell::init(cp);
        }
    }

    #[test]
    fn does_not_compress_mixed_history_and_active_page() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let active = s.get_top_left(Tag::Active).node;
        let _ = s.compress(CompressionMode::Full);
        assert_eq!(s.node(active).storage(), Storage::Resident);
        assert!(s.node(s.first().unwrap()).is_compressed());
        s.deinit();
    }

    #[test]
    fn compresses_only_complete_cold_history_pages() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let active = s.get_top_left(Tag::Active).node;
        let _ = s.compress(CompressionMode::Full);

        let mut current = s.first();
        while let Some(id) = current {
            if id == active {
                assert!(!s.node(id).is_compressed());
            } else {
                assert!(s.node(id).is_compressed());
            }
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn lazily_restores_history_made_active_by_resize() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());

        let total = s.total_rows;
        s.resize(Resize::rows(total as CellCountInt)).unwrap();
        assert_eq!(s.get_top_left(Tag::Active).node, first);
        let _ = s.page(first);
        assert_eq!(s.node(first).storage(), Storage::Resident);
        s.deinit();
    }

    #[test]
    fn full_compression_skips_viewport_range() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 3);
        let first = s.first().unwrap();
        s.scroll(Scroll::Row(s.node_rows(first)));
        let view_first = s.get_top_left(Tag::Viewport).node;
        let view_last = s.get_bottom_right(Tag::Viewport).unwrap().node;
        let _ = s.compress(CompressionMode::Full);

        let mut current = Some(view_first);
        loop {
            let id = current.unwrap();
            assert!(!s.node(id).is_compressed());
            if id == view_last {
                break;
            }
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn leaves_incompressible_page_resident() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let first = s.first().unwrap();
        {
            let page = s.page(first);
            let len = Page::layout(page.capacity).total_size;
            let bytes = unsafe { std::slice::from_raw_parts_mut(page.memory, len) };
            let mut state = 0x1234_5678u32;
            for b in bytes.iter_mut() {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = (state >> 24) as u8;
            }
        }
        let _ = s.compress(CompressionMode::Full);
        assert!(!s.node(first).is_compressed());
        s.deinit();
    }

    #[test]
    fn reset_trimmed_rows_have_default_state() {
        let mut s = init(10, 5);
        let pin = s.pin(active(0, 0)).unwrap();
        set_cell(&mut s, pin, 'A' as u32);
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let row = page.get_row(4);
                (*row).set_wrap(true);
                (*row).set_wrap_continuation(true);
                (*row).set_semantic_prompt(page::SemanticPrompt::Prompt);
            }
        }
        s.resize(Resize::rows(2)).unwrap();
        s.resize(Resize::rows(5)).unwrap();

        let page = s.page(s.first().unwrap());
        let rac = page.get_row_and_cell(0, 4);
        assert_eq!(unsafe { (*rac.cell).codepoint() }, 0);
        assert!(!unsafe { (*rac.row).wrap() });
        assert!(!unsafe { (*rac.row).wrap_continuation() });
        assert_eq!(
            unsafe { (*rac.row).semantic_prompt() },
            page::SemanticPrompt::None
        );
        s.deinit();
    }

    #[test]
    fn max_lines_uses_one_page_minimum() {
        let min = usize::from(initial_capacity(80).rows);
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 4,
            max_size: None,
            max_lines: Some(0),
        })
        .unwrap();
        s.grow_rows(5000).unwrap();
        assert!(s.total_rows - usize::from(s.rows) <= min);
        assert!(s.total_rows > usize::from(s.rows));
        s.deinit();
    }

    #[test]
    fn max_limits_both_enforced() {
        let min_lines = usize::from(initial_capacity(80).rows);
        let mut s = init(80, 4);
        s.grow_rows(5000).unwrap();
        s.set_max_bytes(Some(std_size() * 3));
        s.set_max_lines(Some(min_lines));
        assert!(s.total_rows - usize::from(s.rows) <= min_lines);
        assert!(s.page_size() <= std_size() * 3 || s.total_pages() <= 3);
        s.deinit();
    }

    #[test]
    fn bounded_pruning_after_split_preserves_live_serials() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        let first = s.first().unwrap();
        let old_serial = s.node(first).serial;
        s.split(Pin::at(first, 0, s.node_rows(first) as CellCountInt / 2))
            .unwrap();
        assert!(!s.node_is_valid(first, old_serial));
        fill_last_page(&mut s);
        s.grow().unwrap();
        for id in [s.first().unwrap(), s.last().unwrap()] {
            let serial = s.node(id).serial;
            assert!(s.node_is_valid(id, serial));
        }
        s.deinit();
    }

    #[test]
    fn bounded_pruning_after_front_replacement_preserves_live_serials() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        while s.total_pages() < 2 {
            s.grow().unwrap();
        }
        let old = s.first().unwrap();
        let old_serial = s.node(old).serial;
        let replacement = s.increase_capacity(old, None).unwrap();
        assert_ne!(replacement, old);
        assert!(!s.node_is_valid(old, old_serial));
        fill_last_page(&mut s);
        s.grow().unwrap();
        for id in [s.first().unwrap(), s.last().unwrap()] {
            assert!(s.node_is_valid(id, s.node(id).serial));
        }
        s.deinit();
    }

    #[test]
    fn memory_pool_grow_reuses_erased_page() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);
        s.erase_history(None);
        let free = s.free_pool_pages();
        assert!(free > 0);
        fill_last_page(&mut s);
        let next = s.grow().unwrap().unwrap();
        assert!(next == s.last().unwrap());
        assert_eq!(s.free_pool_pages(), free - 1);
        s.deinit();
        assert_eq!(s.free_pool_pages(), 0);
    }

    #[test]
    fn increase_capacity_styles_projects_from_density() {
        let mut s = init(10, 3);
        let node = s.first().unwrap();
        let cap = s.node_capacity(node);
        let mut style = style::Style::default();
        style.set_bold(true);
        let id = unsafe {
            let page = s.page(node);
            page.styles.add(page.memory, style).unwrap()
        };
        {
            let page = s.page(node);
            for y in 0..3 {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    (*rac.cell).set_codepoint('A' as u32);
                    (*rac.cell).set_style_id(id);
                }
            }
        }
        let new = s
            .increase_capacity(node, Some(IncreaseCapacity::Styles))
            .unwrap();
        assert!(s.node_capacity(new).styles >= cap.styles);
        s.deinit();
    }

    #[test]
    fn compact_then_reset_frees_heap_pages() {
        let mut s = init(10, 4);
        if let Some(new) = s.compact(s.first().unwrap()).unwrap() {
            assert_eq!(s.node(new).owned, Owned::Heap);
            s.reset();
            assert_eq!(s.total_rows, 4);
            assert_eq!(s.node(s.first().unwrap()).owned, Owned::Pool);
        }
        s.deinit();
    }

    #[test]
    fn resize_less_rows_to_one_row_with_content() {
        let mut s = init(10, 6);
        for y in 0..6 {
            let pin = s.pin(active(0, y)).unwrap();
            set_cell(&mut s, pin, 'A' as u32 + y);
        }
        s.resize(Resize::rows(1)).unwrap();
        assert_eq!(s.rows, 1);
        assert_eq!(s.total_rows, 6);
        let cell = s.get_cell(active(0, 0)).unwrap();
        assert_eq!(unsafe { (*cell.cell).codepoint() }, 'F' as u32);
        s.deinit();
    }

    #[test]
    fn resize_more_rows_max_size_zero_no_pull() {
        let mut s = PageList::init(Options {
            cols: 10,
            rows: 3,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap();
        let pin = s.track_pin(s.pin(active(0, 2)).unwrap());
        s.resize(Resize {
            rows: Some(10),
            reflow: false,
            pull_scrollback: false,
            ..Resize::default()
        })
        .unwrap();
        assert_eq!(s.rows, 10);
        assert_eq!(s.total_rows, 10);
        assert_eq!(
            s.point_from_pin(Tag::Active, s.pin_get(pin)),
            Some(active(0, 2))
        );
        s.deinit();
    }
}

#[cfg(test)]
mod stage8_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn grow_cold_pages(s: &mut PageList, count: usize) {
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= count {
                return;
            }
            s.grow().unwrap();
        }
    }

    fn fill_last_page(s: &mut PageList) {
        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
    }

    #[test]
    fn incremental_compression_restarts_after_active_boundary_resize() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());

        let total = s.total_rows as CellCountInt;
        s.resize(Resize::rows(total)).unwrap();
        assert_eq!(s.get_top_left(Tag::Active).node, first);
        let _ = s.page(first);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Complete
        );

        s.resize(Resize::rows(24)).unwrap();
        grow_cold_pages(&mut s, 1);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        assert!(s.node(first).is_compressed());
        s.deinit();
    }

    #[test]
    fn incremental_compression_restarts_after_prune_reuse() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        grow_cold_pages(&mut s, 1);
        assert_eq!(
            s.compress(CompressionMode::Incremental),
            IncrementalCompressionResult::Pending
        );
        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());
        let old_serial = s.node(first).serial;

        fill_last_page(&mut s);
        let reused = s.grow().unwrap().unwrap();
        assert_eq!(reused, first);
        assert_ne!(s.node(reused).serial, old_serial);

        grow_cold_pages(&mut s, 1);
        let _ = s.compress(CompressionMode::Incremental);
        assert_eq!(s.memory_stats().compressed_pages, 1);
        s.deinit();
    }

    #[test]
    fn incremental_compression_restarts_after_earlier_replacement() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 3);
        let _ = s.compress(CompressionMode::Incremental);
        let _ = s.compress(CompressionMode::Incremental);
        let first = s.first().unwrap();
        assert!(s.node(first).is_compressed());

        let old_serial = s.node(first).serial;
        let replacement = s
            .increase_capacity(first, Some(IncreaseCapacity::GraphemeBytes))
            .unwrap();
        assert_ne!(s.node(replacement).serial, old_serial);
        assert!(!s.node(replacement).is_compressed());

        let _ = s.compress(CompressionMode::Incremental);
        assert!(s.node(replacement).is_compressed());
        s.deinit();
    }

    #[test]
    fn bounded_pruning_after_middle_replacement_preserves_live_serials() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(3 * std_size()),
            max_lines: None,
        })
        .unwrap();
        while s.total_pages() < 3 {
            s.grow().unwrap();
        }
        let old = s.next_node(s.first().unwrap()).unwrap();
        let old_serial = s.node(old).serial;
        let replacement = s.increase_capacity(old, None).unwrap();
        assert!(!s.node_is_valid(old, old_serial));

        for _ in 0..2 {
            fill_last_page(&mut s);
            s.grow().unwrap();
            for id in s.live_nodes() {
                assert!(s.node_is_valid(id, s.node(id).serial));
            }
        }
        let _ = replacement;
        s.deinit();
    }

    #[test]
    fn erase_history_moves_pins_to_top_left() {
        let mut s = init(10, 4);
        s.grow_rows(100).unwrap();
        let pin = s.track_pin(s.pin(Point::Screen(Coordinate { x: 2, y: 3 })).unwrap());
        let viewport = s.track_pin(s.pin(Point::Screen(Coordinate { x: 1, y: 4 })).unwrap());
        s.erase_history(None);
        for id in [pin, viewport] {
            let pin = s.pin_get(id);
            assert_eq!(pin.node, s.first().unwrap());
            assert_eq!((pin.x, pin.y), (0, 0));
            assert!(pin.garbage);
        }
        s.deinit();
    }

    #[test]
    fn erase_row_bounded_exhausts_pages() {
        let mut s = init(10, 8);
        for y in 0..8 {
            let pin = s.pin(Point::Active(Coordinate { x: 0, y })).unwrap();
            let page = s.page(pin.node);
            unsafe {
                let rac = page.get_row_and_cell(0, usize::from(pin.y));
                *rac.cell = PageCell::init('A' as u32 + y);
            }
        }
        s.erase_row_bounded(Point::Active(Coordinate { x: 0, y: 2 }), 100)
            .unwrap();
        let page = s.page(s.first().unwrap());
        for y in 0..7u32 {
            let rac = page.get_row_and_cell(0, y as usize);
            assert_eq!(
                unsafe { (*rac.cell).codepoint() },
                'A' as u32 + y + if y >= 2 { 1 } else { 0 }
            );
        }
        let last = unsafe { &*page.get_row(7) };
        assert_eq!(last.semantic_prompt(), page::SemanticPrompt::None);
        s.deinit();
    }

    #[test]
    fn max_lines_applies_to_resize() {
        let min = usize::from(initial_capacity(80).rows);
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 4,
            max_size: None,
            max_lines: Some(0),
        })
        .unwrap();
        s.grow_rows(5000).unwrap();
        s.resize(Resize::rows(40)).unwrap();
        assert!(s.total_rows - usize::from(s.rows) <= min);
        s.deinit();
    }

    #[test]
    fn memory_pool_never_touches_idle_page_memory() {
        let mut s = init(80, 24);
        let id = s.create_page_node(STD_CAPACITY).unwrap();
        s.destroy_node_ext(id, DestroyMode::Retain, true);
        let len = std_size();
        let ptr = s.pool.pages.last().unwrap().memory.as_ptr();
        unsafe {
            std::ptr::write_bytes(ptr, 0x5A, len);
        }
        s.pool.reset(ResetMode::RetainCapacity);
        let page = &s.pool.pages[s.pool.pages.len() - 1];
        let bytes = unsafe { std::slice::from_raw_parts(page.memory.as_ptr(), len) };
        assert!(bytes.iter().all(|b| *b == 0x5A));
        s.deinit();
    }

    #[test]
    fn clear_history_releases_compressed_and_idle_backing() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, PAGE_PREHEAT);
        s.erase_history(None);

        grow_cold_pages(&mut s, 1);
        s.compress(CompressionMode::Full);
        assert!(s.memory_stats().compressed_pages > 0);
        assert!(s.free_pool_pages() > 0);

        s.clear_history();

        assert_eq!(s.total_rows(), 24);
        assert_eq!(s.memory_stats().compressed_pages, 0);
        assert_eq!(s.free_pool_pages(), 0);
        assert_eq!(s.memory_usage().virtual_bytes, s.page_size());
    }

    #[test]
    fn grow_reuses_pruned_page_for_larger_layout() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        grow_cold_pages(&mut s, 1);
        let first = s.first().unwrap();
        fill_last_page(&mut s);
        let reused = s.grow().unwrap().unwrap();
        assert_eq!(reused, first);
        assert!(s.page_size() <= 2 * std_size() + std_size());
        s.deinit();
    }

    #[test]
    fn grow_carries_used_capacity_to_next_page() {
        let mut s = init(80, 24);
        let mut node = s.last().unwrap();
        while s.node_capacity(node).styles < 4 * STD_CAPACITY.styles {
            node = s
                .increase_capacity(node, Some(IncreaseCapacity::Styles))
                .unwrap();
        }
        let styles = s.node_capacity(node).styles;
        {
            let page = s.page(node);
            for i in 0..(page.styles.capacity() / 2) {
                let mut style = style::Style::default();
                style.set_bg_color(style::Color::rgb(crate::terminal::color::RGB::new(
                    i as u8,
                    (i >> 8) as u8,
                    0,
                )));
                let _ = unsafe { page.styles.add(page.memory, style) };
            }
        }

        while s.node_rows(node) < usize::from(s.node_capacity(node).rows) {
            s.grow().unwrap();
        }
        let second = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(second).styles, styles);

        while s.node_rows(second) < usize::from(s.node_capacity(second).rows) {
            s.grow().unwrap();
        }
        let third = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(third).styles, styles);

        while s.node_rows(third) < usize::from(s.node_capacity(third).rows) {
            s.grow().unwrap();
        }
        let fourth = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(fourth), initial_capacity(s.cols));
        s.deinit();
    }

    #[test]
    fn grow_keeps_capacity_through_light_pages() {
        let mut s = init(80, 24);
        let mut node = s.last().unwrap();
        for _ in 0..2 {
            node = s
                .increase_capacity(node, Some(IncreaseCapacity::Styles))
                .unwrap();
        }
        let styles = s.node_capacity(node).styles;
        {
            let page = s.page(node);
            for i in 0..(page.styles.capacity() / 2) {
                let mut style = style::Style::default();
                style.set_bg_color(style::Color::rgb(crate::terminal::color::RGB::new(
                    i as u8,
                    (i >> 8) as u8,
                    0,
                )));
                let _ = unsafe { page.styles.add(page.memory, style) };
            }
        }

        while s.node_rows(node) < usize::from(s.node_capacity(node).rows) {
            s.grow().unwrap();
        }
        for _ in 0..(GROW_HINT_PAGES - 1) {
            node = s.grow().unwrap().unwrap();
            assert_eq!(s.node_capacity(node).styles, styles);
            {
                let page = s.page(node);
                for i in 0..12 {
                    let mut style = style::Style::default();
                    style
                        .set_bg_color(style::Color::rgb(crate::terminal::color::RGB::new(i, 1, 1)));
                    let _ = unsafe { page.styles.add(page.memory, style) };
                }
            }
            while s.node_rows(node) < usize::from(s.node_capacity(node).rows) {
                s.grow().unwrap();
            }
        }

        node = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(node).styles, styles);
        while s.node_rows(node) < usize::from(s.node_capacity(node).rows) {
            s.grow().unwrap();
        }
        node = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(node).styles, styles);
        while s.node_rows(node) < usize::from(s.node_capacity(node).rows) {
            s.grow().unwrap();
        }
        node = s.grow().unwrap().unwrap();
        assert_eq!(s.node_capacity(node), initial_capacity(s.cols));
        s.deinit();
    }
}

#[cfg(test)]
mod stage9_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn grow_cold_pages(s: &mut PageList, count: usize) {
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= count {
                return;
            }
            s.grow().unwrap();
        }
    }

    #[test]
    fn incremental_compression_skips_spanning_viewport() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 3);
        let first = s.first().unwrap();
        s.scroll(Scroll::Row(s.node_rows(first)));
        let view_first = s.get_top_left(Tag::Viewport).node;
        let view_last = s.get_bottom_right(Tag::Viewport).unwrap().node;

        assert_eq!(
            s.compress(CompressionMode::Drain),
            IncrementalCompressionResult::Complete
        );
        let mut current = Some(view_first);
        loop {
            let id = current.unwrap();
            assert!(!s.node(id).is_compressed());
            if id == view_last {
                break;
            }
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn max_lines_larger_limit_is_not_rounded_down() {
        let min = usize::from(initial_capacity(80).rows);
        let requested = min + 500;
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 4,
            max_size: None,
            max_lines: Some(requested),
        })
        .unwrap();
        s.grow_rows(5000).unwrap();
        let history = s.total_rows - usize::from(s.rows);
        assert!(history <= requested);
        assert!(history >= min);
        s.deinit();
    }

    #[test]
    fn clone_less_than_active_on_narrower_page() {
        let mut builder = Builder::init(Options::new(4, 4)).unwrap();
        let page = builder
            .allocate_page(Capacity {
                cols: 2,
                rows: 4,
                ..STD_CAPACITY
            })
            .unwrap();
        builder.page(page).size.rows = 4;
        let mut s = builder.finish().unwrap();
        let mut cloned = s
            .clone(Clone {
                top: Point::Screen(Coordinate { x: 0, y: 0 }),
                bot: Some(Point::Screen(Coordinate { x: 0, y: 1 })),
                tracked_pins: None,
            })
            .unwrap();
        assert_eq!(cloned.rows, 4);
        assert_eq!(cloned.total_rows, 4);
        assert_eq!(cloned.total_rows(), 4);
        cloned.deinit();
        s.deinit();
    }

    #[test]
    fn erase_row_bounded_multi_page_invalidates_viewport_cache() {
        let mut s = init(80, 4);
        s.grow_rows(3000).unwrap();
        let first_rows = s.node_rows(s.first().unwrap());
        let target = first_rows - 1;
        s.scroll(Scroll::Row(target));
        let before = s.scrollbar().offset;
        s.erase_row_bounded(
            Point::Screen(Coordinate {
                x: 0,
                y: (first_rows - 2) as u32,
            }),
            3,
        )
        .unwrap();
        assert_eq!(s.scrollbar().offset, before - 1);
        s.deinit();
    }

    #[test]
    fn reset_reuses_node_slots_but_invalidates_serials() {
        let mut s = init(10, 4);
        let old_first = s.first().unwrap();
        let old_serial = s.node(old_first).serial;
        s.reset();
        let new_first = s.first().unwrap();
        // Pool reuse commonly hands the same slot back, but the generation
        // must still differ.
        assert_eq!(new_first, old_first);
        assert_ne!(s.node(new_first).serial, old_serial);
        assert!(!s.node_is_valid(old_first, old_serial));
        assert!(s.node_is_valid(new_first, s.node(new_first).serial));
        s.deinit();
    }

    #[test]
    fn erase_active_regrown_rows_have_default_metadata() {
        let mut s = init(10, 4);
        {
            let page = s.page(s.first().unwrap());
            for y in 0..2 {
                let rac = page.get_row_and_cell(0, y);
                unsafe {
                    (*rac.row).set_wrap(true);
                    (*rac.row).set_wrap_continuation(true);
                    (*rac.row).set_semantic_prompt(page::SemanticPrompt::Prompt);
                }
            }
        }
        s.erase_active(1);
        let page = s.page(s.first().unwrap());
        for y in 0..4 {
            let row = unsafe { &*page.get_row(y) };
            assert!(!row.wrap());
            assert!(!row.wrap_continuation());
            assert_eq!(row.semantic_prompt(), page::SemanticPrompt::None);
        }
        s.deinit();
    }
}

#[cfg(test)]
mod stage10_tests {
    use super::*;

    fn init(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).unwrap()
    }

    fn grow_cold_pages(s: &mut PageList, count: usize) {
        loop {
            let active = s.get_top_left(Tag::Active).node;
            let mut cold = 0;
            let mut current = s.first();
            while let Some(id) = current {
                if id == active {
                    break;
                }
                cold += 1;
                current = s.next_node(id);
            }
            if cold >= count {
                return;
            }
            s.grow().unwrap();
        }
    }

    fn corrupt_compressed(s: &mut PageList, node: NodeId) {
        let Some(Data::Compressed(compressed)) = s.node_mut(node).data.as_mut() else {
            panic!("node is not compressed");
        };
        for b in compressed.encoded.iter_mut() {
            *b ^= 0xFF;
        }
    }

    #[test]
    fn compression_scratch_preserves_page_limits_across_reuse() {
        let mut scratch = CompressionScratch::new(8192);
        let first = scratch.encode(&[42; 8192]).unwrap();

        // This fits the workspace but would expand the smaller page.
        let unique: [u8; 256] = std::array::from_fn(|i| i as u8);
        assert!(scratch.encode(&unique).is_none());
        let second = scratch.encode(&[17; 4096]).unwrap();

        let mut restored = [0; 8192];
        lz4::decompress(&first, &mut restored).unwrap();
        assert_eq!(restored, [42; 8192]);
        lz4::decompress(&second, &mut restored[..4096]).unwrap();
        assert_eq!(restored[..4096], [17; 4096]);
    }

    #[test]
    fn compression_uses_temporary_scratch_for_oversized_page() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 1);
        let first = s.first().unwrap();
        let mut node = first;
        while Page::layout(s.node_capacity(node)).total_size <= std_size() {
            node = s
                .increase_capacity(node, Some(IncreaseCapacity::GraphemeBytes))
                .unwrap();
        }
        assert!(Page::layout(s.node_capacity(node)).total_size > std_size());
        let _ = s.compress(CompressionMode::Full);
        assert!(s.node(node).is_compressed());
        assert!(s.memory_stats().encoded_bytes > 0);
        s.deinit();
    }

    #[test]
    fn reset_discards_malformed_compressed_data() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        corrupt_compressed(&mut s, first);
        s.reset();
        assert_eq!(s.total_rows, 24);
        s.deinit();
    }

    #[test]
    fn deinit_discards_malformed_compressed_data() {
        let mut s = init(80, 24);
        grow_cold_pages(&mut s, 2);
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        corrupt_compressed(&mut s, first);
        s.deinit();
    }

    #[test]
    fn prune_reuses_malformed_compressed_page_memory() {
        let mut s = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(2 * std_size()),
            max_lines: None,
        })
        .unwrap();
        grow_cold_pages(&mut s, 1);
        let _ = s.compress(CompressionMode::Full);
        let first = s.first().unwrap();
        corrupt_compressed(&mut s, first);

        let last = s.last().unwrap();
        while s.node_rows(last) < usize::from(s.node_capacity(last).rows) {
            s.grow().unwrap();
        }
        s.grow().unwrap();
        assert!(s.total_rows >= 24);
        s.deinit();
    }

    #[test]
    fn max_lines_can_be_raised() {
        let min = usize::from(initial_capacity(80).rows);
        let mut s = init(80, 4);
        s.grow_rows(5000).unwrap();
        s.set_max_lines(Some(min));
        let limited = s.total_rows;
        s.set_max_lines(Some(min + 500));
        assert_eq!(s.total_rows, limited);
        s.set_max_lines(None);
        assert_eq!(s.total_rows, limited);
        s.deinit();
    }

    #[test]
    fn resize_more_cols_fast_path_with_spacer_head() {
        let mut s = init(10, 3);
        s.resize(Resize::cols(2)).unwrap();
        {
            let page = s.page(s.first().unwrap());
            unsafe {
                let rac = page.get_row_and_cell(1, 0);
                (*rac.cell).set_wide(page::Wide::SpacerHead);
            }
        }
        s.resize(Resize::cols(5)).unwrap();
        assert_eq!(s.cols, 5);
        let mut current = s.first();
        while let Some(id) = current {
            assert_eq!(s.node_cols(id), 5);
            current = s.next_node(id);
        }
        s.deinit();
    }

    #[test]
    fn erase_history_reaccounts_page_size() {
        let mut s = init(80, 24);
        s.grow_rows(5000).unwrap();
        let before_size = s.page_size();
        let before_pages = s.total_pages();
        s.erase_history(None);
        assert!(s.total_pages() < before_pages);
        assert!(s.page_size() < before_size);
        assert!(s.page_size() >= std_size());
        s.deinit();
    }
}

#[cfg(test)]
mod stage12_tests {
    use super::*;

    fn init() -> PageList {
        PageList::init(Options {
            cols: 10,
            rows: 20,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap()
    }

    fn screen(x: CellCountInt, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    fn set_cell(
        list: &mut PageList,
        x: CellCountInt,
        y: u32,
        cp: u32,
        semantic: page::SemanticContent,
    ) {
        let pin = list.pin(screen(x, y)).unwrap();
        let page = list.page(pin.node);
        unsafe {
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            (*rac.cell).set_codepoint(cp);
            (*rac.cell).set_semantic_content(semantic);
        }
    }

    fn set_prompt_row(list: &mut PageList, y: u32) {
        let pin = list.pin(screen(0, y)).unwrap();
        let page = list.page(pin.node);
        unsafe {
            (*page.get_row(usize::from(pin.y))).set_semantic_prompt(page::SemanticPrompt::Prompt)
        };
    }

    fn mark_cells(
        list: &mut PageList,
        y: u32,
        start: CellCountInt,
        end: CellCountInt,
        sem: page::SemanticContent,
    ) {
        for x in start..end {
            let pin = list.pin(screen(x, y)).unwrap();
            let page = list.page(pin.node);
            unsafe {
                let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
                (*rac.cell).set_semantic_content(sem);
            }
        }
    }

    fn cells_text(
        list: &mut PageList,
        y: u32,
        start: CellCountInt,
        end: CellCountInt,
        cp: u32,
        sem: page::SemanticContent,
    ) {
        for x in start..end {
            set_cell(list, x, y, cp, sem);
        }
    }

    #[test]
    fn highlight_prompt() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 5, 'A' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 5, 8, 'B' as u32, page::SemanticContent::Input);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(2, 5)).unwrap(), page::SemanticContent::Prompt)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(7, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_prompt_with_output() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 3, 7, 'l' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 5, 7, 10, 'o' as u32, page::SemanticContent::Output);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Prompt)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(6, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_prompt_multiline() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 10, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 6, 0, 5, 'c' as u32, page::SemanticContent::Input);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(2, 5)).unwrap(), page::SemanticContent::Prompt)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(4, 6)));
        s.deinit();
    }

    #[test]
    fn highlight_prompt_only() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 5, '$' as u32, page::SemanticContent::Prompt);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Prompt)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(4, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_prompt_to_end_of_screen() {
        let mut s = init();
        set_prompt_row(&mut s, 15);
        cells_text(&mut s, 15, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 15, 3, 8, 'c' as u32, page::SemanticContent::Input);

        let hl = s
            .highlight_semantic_content(
                s.pin(screen(0, 15)).unwrap(),
                page::SemanticContent::Prompt,
            )
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 15)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(7, 15)));
        s.deinit();
    }

    #[test]
    fn highlight_input_basic() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 3, 8, 'l' as u32, page::SemanticContent::Input);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Input)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(3, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(7, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_input_with_output() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 2, 5, 'c' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 5, 5, 10, 'o' as u32, page::SemanticContent::Output);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Input)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(2, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(4, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_input_multiline_with_continuation() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 2, 10, 'c' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 6, 0, 2, '>' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 6, 2, 6, 'd' as u32, page::SemanticContent::Input);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Input)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(2, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(5, 6)));
        s.deinit();
    }

    #[test]
    fn highlight_input_no_input_returns_null() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 3, 10, 'o' as u32, page::SemanticContent::Output);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Input);
        assert!(hl.is_none());
        s.deinit();
    }

    #[test]
    fn highlight_input_to_end_of_screen() {
        let mut s = init();
        set_prompt_row(&mut s, 15);
        cells_text(&mut s, 15, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 15, 2, 7, 'c' as u32, page::SemanticContent::Input);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 15)).unwrap(), page::SemanticContent::Input)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(2, 15)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(6, 15)));
        s.deinit();
    }

    #[test]
    fn highlight_input_prompt_only_returns_null() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 10, '$' as u32, page::SemanticContent::Prompt);
        for y in 6..10 {
            mark_cells(&mut s, y, 0, 10, page::SemanticContent::Prompt);
        }
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Input);
        assert!(hl.is_none());
        s.deinit();
    }

    #[test]
    fn highlight_output_basic() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 2, 5, 'l' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 5, 5, 8, 'o' as u32, page::SemanticContent::Output);
        mark_cells(&mut s, 5, 8, 10, page::SemanticContent::Prompt);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Output)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(5, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(7, 5)));
        s.deinit();
    }

    #[test]
    fn highlight_output_multiline() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 2, 4, 'l' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 5, 4, 10, 'o' as u32, page::SemanticContent::Output);
        cells_text(&mut s, 6, 0, 10, 'o' as u32, page::SemanticContent::Output);
        cells_text(&mut s, 7, 0, 5, 'o' as u32, page::SemanticContent::Output);
        mark_cells(&mut s, 7, 5, 10, page::SemanticContent::Input);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Output)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(4, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(4, 7)));
        s.deinit();
    }

    #[test]
    fn highlight_output_stops_at_next_prompt() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 2, 4, 'l' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 5, 4, 10, 'o' as u32, page::SemanticContent::Output);
        cells_text(&mut s, 6, 0, 3, 'o' as u32, page::SemanticContent::Output);
        cells_text(&mut s, 6, 3, 6, '$' as u32, page::SemanticContent::Prompt);
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Output)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(4, 5)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(2, 6)));
        s.deinit();
    }

    #[test]
    fn highlight_output_to_end_of_screen() {
        let mut s = init();
        set_prompt_row(&mut s, 15);
        cells_text(&mut s, 15, 0, 2, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 15, 2, 4, 'c' as u32, page::SemanticContent::Input);
        cells_text(&mut s, 15, 4, 10, 'o' as u32, page::SemanticContent::Output);
        cells_text(&mut s, 16, 0, 8, 'o' as u32, page::SemanticContent::Output);
        mark_cells(&mut s, 16, 8, 10, page::SemanticContent::Prompt);

        let hl = s
            .highlight_semantic_content(
                s.pin(screen(0, 15)).unwrap(),
                page::SemanticContent::Output,
            )
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(4, 15)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(7, 16)));
        s.deinit();
    }

    #[test]
    fn highlight_output_no_output_returns_null() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 5, 3, 10, 'c' as u32, page::SemanticContent::Input);
        for y in 6..10 {
            mark_cells(&mut s, y, 0, 10, page::SemanticContent::Input);
        }
        set_prompt_row(&mut s, 10);

        let hl = s.highlight_semantic_content(
            s.pin(screen(0, 5)).unwrap(),
            page::SemanticContent::Output,
        );
        assert!(hl.is_none());
        s.deinit();
    }

    #[test]
    fn highlight_output_skips_empty_cells() {
        let mut s = init();
        set_prompt_row(&mut s, 5);
        cells_text(&mut s, 5, 0, 3, '$' as u32, page::SemanticContent::Prompt);
        cells_text(&mut s, 6, 0, 4, 'l' as u32, page::SemanticContent::Input);
        for y in 7..9 {
            cells_text(&mut s, y, 0, 5, 'o' as u32, page::SemanticContent::Output);
        }
        set_prompt_row(&mut s, 10);

        let hl = s
            .highlight_semantic_content(s.pin(screen(0, 5)).unwrap(), page::SemanticContent::Output)
            .unwrap();
        assert_eq!(s.point_from_pin(Tag::Screen, hl.start), Some(screen(0, 7)));
        assert_eq!(s.point_from_pin(Tag::Screen, hl.end), Some(screen(4, 8)));
        s.deinit();
    }
}
