//! A reference-counted set stored in a movable backing buffer.
//!
//! This set is created with some capacity in mind. The exact memory
//! requirement for a capacity can be obtained from [`RefCountedSetLayout`].
//! When the set is full, adding returns [`AddError::OutOfMemory`] and the
//! caller decides what to do, usually by growing the set.
//!
//! Each item has a reference count. Call [`release`](RefCountedSet::release)
//! once for every reference no longer needed. An item whose count reaches zero
//! is dead: [`lookup`](RefCountedSet::lookup) won't find it, and a later `add`
//! may give its ID to a different value.
//!
//! Dead items are removed later, when the set needs their ID or their slot in
//! the table. The context's [`deleted`](Context::deleted) callback runs then.
//!
//! The backing data structure is an open-addressed hash table with linear
//! probing and Robin Hood hashing, plus a flat array of items. The table maps
//! values to item IDs, which are indices in the item array containing the
//! item's value and reference count. ID 0 is reserved.
//!
//! This is a port of `src/terminal/ref_counted_set.zig`.

use std::marker::PhantomData;
use std::mem::{MaybeUninit, align_of, size_of};

use super::size::{Offset, OffsetBuf};

/// Integer types usable for IDs and reference counts.
pub trait SetInt: Copy + Eq + Ord + std::fmt::Debug {
    const ZERO: Self;
    const ONE: Self;
    const MAX: Self;

    fn to_usize(self) -> usize;
    fn from_usize(value: usize) -> Self;
    fn wrapping_add(self, rhs: Self) -> Self;
    fn wrapping_sub(self, rhs: Self) -> Self;
    fn bitand(self, rhs: Self) -> Self;
}

macro_rules! impl_set_int {
    ($ty:ty) => {
        impl SetInt for $ty {
            const ZERO: Self = 0;
            const ONE: Self = 1;
            const MAX: Self = <$ty>::MAX;

            fn to_usize(self) -> usize {
                self as usize
            }

            fn from_usize(value: usize) -> Self {
                assert!(value <= Self::MAX as usize);
                value as Self
            }

            fn wrapping_add(self, rhs: Self) -> Self {
                <$ty>::wrapping_add(self, rhs)
            }

            fn wrapping_sub(self, rhs: Self) -> Self {
                <$ty>::wrapping_sub(self, rhs)
            }

            fn bitand(self, rhs: Self) -> Self {
                self & rhs
            }
        }
    };
}

impl_set_int!(u8);
impl_set_int!(u16);
impl_set_int!(u32);
impl_set_int!(u64);
impl_set_int!(usize);

/// Behavior used by a [`RefCountedSet`].
pub trait Context<T> {
    /// Return a hash for an item.
    fn hash(&self, value: &T) -> u64;

    /// Check two items for equality.
    ///
    /// The first value is from an `add` or `lookup` call; the second is
    /// guaranteed to be resident in the set.
    fn eql(&self, a: &T, b: &T) -> bool;

    /// Optional deletion callback.
    ///
    /// This is called whenever an item is finally deleted. The default does
    /// nothing; contexts with owned resources override it.
    fn deleted(&self, _value: &T) {}
}

/// The metadata for one set item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Metadata<Id, Ref> {
    /// The bucket in the hash table where this item is referenced.
    pub bucket: Id,

    /// Probe sequence length used for Robin Hood hashing.
    pub psl: Id,

    /// The reference count for this item.
    pub ref_count: Ref,
}

/// A single set item.
#[derive(Debug)]
#[repr(C)]
pub struct Item<T, Id, Ref> {
    /// The value this item represents. Only initialized while referenced.
    pub value: MaybeUninit<T>,

    /// Metadata for this item.
    pub meta: Metadata<Id, Ref>,
}

impl<T, Id: SetInt, Ref: SetInt> Item<T, Id, Ref> {
    const fn new_uninit() -> Self {
        Self {
            value: MaybeUninit::uninit(),
            meta: Metadata {
                bucket: Id::MAX,
                psl: Id::ZERO,
                ref_count: Ref::ZERO,
            },
        }
    }

    const fn new(value: T) -> Self {
        Self {
            value: MaybeUninit::new(value),
            meta: Metadata {
                bucket: Id::MAX,
                psl: Id::ZERO,
                ref_count: Ref::ZERO,
            },
        }
    }

    /// Return a reference to the initialized value.
    ///
    /// # Safety
    ///
    /// The item must contain a live value.
    const unsafe fn value_ref(&self) -> &T {
        unsafe { self.value.assume_init_ref() }
    }

    /// Return a mutable reference to the initialized value.
    ///
    /// # Safety
    ///
    /// The item must contain a live value and the caller must have exclusive
    /// access.
    #[allow(dead_code)]
    const unsafe fn value_mut(&mut self) -> &mut T {
        unsafe { self.value.assume_init_mut() }
    }
}

/// The memory layout for a [`RefCountedSet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefCountedSetLayout<T, Id, Ref> {
    pub cap: usize,
    pub table_cap: usize,
    pub table_mask: Id,
    pub table_start: usize,
    pub items_start: usize,
    pub total_size: usize,
    marker: PhantomData<fn() -> (T, Ref)>,
}

impl<T, Id: SetInt, Ref: SetInt> RefCountedSetLayout<T, Id, Ref> {
    /// Return the memory layout for the desired capacity.
    ///
    /// The capacity is rounded up to a power of two for the hash table. The
    /// returned `cap` is one more than the number of items the set can store
    /// because ID 0 is reserved.
    pub fn init(cap: usize) -> Self {
        assert!(cap <= Id::MAX.to_usize() + 1);

        if cap == 0 {
            return Self {
                cap: 0,
                table_cap: 0,
                table_mask: Id::ZERO,
                table_start: 0,
                items_start: 0,
                total_size: 0,
                marker: PhantomData,
            };
        }

        let table_cap = cap.next_power_of_two();
        let items_cap =
            (RefCountedSet::<T, Id, Ref, DummyContext>::LOAD_FACTOR * table_cap as f64) as usize;

        let table_mask = Id::from_usize(table_cap - 1);

        let table_start = 0;
        let table_end = table_start + table_cap * size_of::<Id>();

        let items_start = align_forward(table_end, align_of::<Item<T, Id, Ref>>());
        let items_end = items_start + items_cap * size_of::<Item<T, Id, Ref>>();

        assert!(items_end <= u32::MAX as usize);

        Self {
            cap: items_cap,
            table_cap,
            table_mask,
            table_start,
            items_start,
            total_size: items_end,
            marker: PhantomData,
        }
    }
}

/// Dummy context used only to access associated constants in layout code.
#[derive(Clone, Copy)]
struct DummyContext;

impl<T> Context<T> for DummyContext {
    fn hash(&self, _value: &T) -> u64 {
        0
    }

    fn eql(&self, _a: &T, _b: &T) -> bool {
        false
    }
}

/// A reference counted set.
pub struct RefCountedSet<T, Id: SetInt, Ref: SetInt, C: Context<T> + Copy> {
    /// The hash table of item indices.
    table: Offset<Id>,

    /// Maximum probe sequence length currently present.
    max_psl: Id,

    /// Number of items at each probe sequence length.
    psl_stats: [Id; 32],

    /// The backing store of items.
    items: Offset<Item<T, Id, Ref>>,

    /// Number of living items.
    living: usize,

    /// The next index to store an item at. ID 0 is reserved.
    pub next_id: Id,

    /// Where `reclaim_dead_id` resumes searching.
    free_cursor: Id,

    layout: RefCountedSetLayout<T, Id, Ref>,

    context: C,
}

impl<T: Copy, Id: SetInt, Ref: SetInt, C: Context<T> + Copy> Clone
    for RefCountedSet<T, Id, Ref, C>
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Copy, Id: SetInt, Ref: SetInt, C: Context<T> + Copy> Copy for RefCountedSet<T, Id, Ref, C> {}

impl<T, Id: SetInt, Ref: SetInt, C: Context<T> + Copy> RefCountedSet<T, Id, Ref, C> {
    pub const LOAD_FACTOR: f64 = 0.8125;

    /// Alignment of the backing allocation.
    pub const BASE_ALIGN: usize = max_usize(
        align_of::<C>(),
        max_usize(
            align_of::<RefCountedSetLayout<T, Id, Ref>>(),
            max_usize(align_of::<Item<T, Id, Ref>>(), align_of::<Id>()),
        ),
    );

    /// Return the minimum capacity needed to store `n` items, accounting for
    /// the load factor and the reserved ID 0.
    pub fn capacity_for_count(n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (((n + 1) as f64) / Self::LOAD_FACTOR).ceil() as usize
    }

    /// Return the memory layout for the given capacity.
    pub fn layout(cap: usize) -> RefCountedSetLayout<T, Id, Ref> {
        RefCountedSetLayout::init(cap)
    }

    /// The number of items this set can hold.
    pub const fn capacity(&self) -> usize {
        self.layout.cap
    }

    /// Initialize the set in the given backing buffer.
    ///
    /// # Safety
    ///
    /// `base` must point to a live allocation containing at least
    /// `l.total_size` writable bytes.
    pub unsafe fn init(base: OffsetBuf, l: RefCountedSetLayout<T, Id, Ref>, context: C) -> Self {
        assert!((base.start() as usize).is_multiple_of(Self::BASE_ALIGN));

        let table = base.member::<Id>(l.table_start);
        let items = base.member::<Item<T, Id, Ref>>(l.items_start);

        let table_slice =
            unsafe { std::slice::from_raw_parts_mut(table.ptr(base.base()), l.table_cap) };
        table_slice.fill(Id::ZERO);

        let items_ptr = unsafe { items.ptr(base.base()) };
        for i in 0..l.cap {
            unsafe {
                items_ptr.add(i).write(Item::new_uninit());
            }
        }

        Self::from_parts(table, items, l, context)
    }

    /// Initialize over memory the caller guarantees is already zero-filled.
    ///
    /// This writes nothing to the backing buffer, so fresh OS pages behind the
    /// table and items stay untouched until the first `add`. The caller must
    /// ensure the backing memory is zero.
    pub fn init_assume_zeroed(
        base: OffsetBuf,
        l: RefCountedSetLayout<T, Id, Ref>,
        context: C,
    ) -> Self {
        assert!((base.start() as usize).is_multiple_of(Self::BASE_ALIGN));

        Self::from_parts(
            base.member::<Id>(l.table_start),
            base.member::<Item<T, Id, Ref>>(l.items_start),
            l,
            context,
        )
    }

    const fn from_parts(
        table: Offset<Id>,
        items: Offset<Item<T, Id, Ref>>,
        layout: RefCountedSetLayout<T, Id, Ref>,
        context: C,
    ) -> Self {
        Self {
            table,
            max_psl: Id::ZERO,
            psl_stats: [Id::ZERO; 32],
            items,
            living: 0,
            next_id: Id::ONE,
            free_cursor: Id::ONE,
            layout,
            context,
        }
    }

    /// Add `value` to the set and take one reference to it.
    ///
    /// If an equal value is already present, returns its ID and leaves the
    /// existing copy in the set. Otherwise returns the ID assigned to the new
    /// item.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn add(&mut self, base: *mut u8, value: T) -> Result<Id, AddError> {
        let ctx = self.context;
        unsafe { self.add_context(base, value, ctx) }
    }

    /// Add using an explicit context.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn add_context(&mut self, base: *mut u8, value: T, ctx: C) -> Result<Id, AddError> {
        let items = unsafe { self.items.ptr(base) };

        // Trim dead items from the end of the list.
        while self.next_id > Id::ONE
            && unsafe { (*items.add(self.next_id.to_usize() - 1)).meta.ref_count } == Ref::ZERO
        {
            self.next_id = self.next_id.wrapping_sub(Id::ONE);
            unsafe {
                self.delete_item(base, self.next_id, ctx);
            }
        }

        // If the item already exists, return it.
        if let Some(id) = unsafe { self.lookup_context(base, &value, ctx) } {
            // The value passed in is being replaced by the resident value.
            ctx.deleted(&value);

            let item = unsafe { &mut *items.add(id.to_usize()) };
            item.meta.ref_count = item.meta.ref_count.wrapping_add(Ref::ONE);
            return Ok(id);
        }

        // The hash function may be poor or subverted. Keep PSL handling
        // bounded by claiming out-of-memory before a probe would exceed the
        // statistics array.
        if self.psl_stats[self.psl_stats.len() - 1] > Id::ZERO {
            return Err(AddError::OutOfMemory);
        }

        // If the item doesn't exist, we need an available ID.
        if self.next_id.to_usize() >= self.layout.cap {
            // Every ID is taken. Reuse a dead one if at least 10% are dead.
            let reuse_threshold = 0.9;
            let threshold = (self.layout.cap as f64 * reuse_threshold) as usize;
            if self.living < threshold {
                let dead_id = unsafe { self.reclaim_dead_id(base, ctx) }
                    .expect("reference counted set bookkeeping is inconsistent");

                let id = unsafe { self.insert(base, value, dead_id, ctx) };
                let item = unsafe { &mut *items.add(id.to_usize()) };
                item.meta.ref_count = item.meta.ref_count.wrapping_add(Ref::ONE);
                assert_eq!(item.meta.ref_count, Ref::ONE);
                self.living += 1;

                // `insert` may reuse a smaller dead ID it reaped on its way,
                // leaving `dead_id` dead and out of the table.
                if id != dead_id {
                    self.free_cursor = dead_id;
                }

                return Ok(id);
            }

            return Err(AddError::OutOfMemory);
        }

        let id = unsafe { self.insert(base, value, self.next_id, ctx) };
        let item = unsafe { &mut *items.add(id.to_usize()) };
        item.meta.ref_count = item.meta.ref_count.wrapping_add(Ref::ONE);
        assert_eq!(item.meta.ref_count, Ref::ONE);
        self.living += 1;

        // `insert` may return a different ID by reusing a dead item.
        if id == self.next_id {
            self.next_id = self.next_id.wrapping_add(Id::ONE);
        }

        Ok(id)
    }

    /// Add an item if not present and increment its ref count, preferring the
    /// provided ID.
    ///
    /// Returns `None` if the provided ID was used, or the actual ID otherwise.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn add_with_id(
        &mut self,
        base: *mut u8,
        value: T,
        id: Id,
    ) -> Result<Option<Id>, AddError> {
        let ctx = self.context;
        unsafe { self.add_with_id_context(base, value, id, ctx) }
    }

    /// Add with an explicit context and preferred ID.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn add_with_id_context(
        &mut self,
        base: *mut u8,
        value: T,
        id: Id,
        ctx: C,
    ) -> Result<Option<Id>, AddError> {
        let items = unsafe { self.items.ptr(base) };

        assert!(id > Id::ZERO);

        if id < self.next_id {
            let item = unsafe { &mut *items.add(id.to_usize()) };
            if item.meta.ref_count == Ref::ZERO {
                // The requested ID is dead. If the value exists under another
                // ID, reference that instead.
                if let Some(existing_id) = unsafe { self.lookup_context(base, &value, ctx) } {
                    ctx.deleted(&value);
                    let existing = unsafe { &mut *items.add(existing_id.to_usize()) };
                    existing.meta.ref_count = existing.meta.ref_count.wrapping_add(Ref::ONE);
                    return Ok(Some(existing_id));
                }

                if self.psl_stats[self.psl_stats.len() - 1] > Id::ZERO {
                    return Err(AddError::OutOfMemory);
                }

                unsafe {
                    self.delete_item(base, id, ctx);
                }
                let added_id = unsafe { self.insert(base, value, id, ctx) };
                let added = unsafe { &mut *items.add(added_id.to_usize()) };
                added.meta.ref_count = added.meta.ref_count.wrapping_add(Ref::ONE);
                self.living += 1;

                return if added_id == id {
                    Ok(None)
                } else {
                    Ok(Some(added_id))
                };
            } else if ctx.eql(&value, unsafe { item.value_ref() }) {
                ctx.deleted(&value);
                item.meta.ref_count = item.meta.ref_count.wrapping_add(Ref::ONE);
                return Ok(None);
            }
        }

        unsafe { self.add_context(base, value, ctx) }.map(Some)
    }

    /// Increment an item's reference count.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn use_ref(&self, base: *mut u8, id: Id) {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &mut *items.add(id.to_usize()) };
        assert!(item.meta.ref_count > Ref::ZERO);
        item.meta.ref_count = item.meta.ref_count.wrapping_add(Ref::ONE);
    }

    /// Increment an item's reference count by `n`.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn use_multiple(&self, base: *mut u8, id: Id, n: Ref) {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &mut *items.add(id.to_usize()) };
        assert!(item.meta.ref_count > Ref::ZERO);
        item.meta.ref_count = item.meta.ref_count.wrapping_add(n);
    }

    /// Get an item by ID without incrementing its reference count.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation and the
    /// returned reference is only valid while the backing memory is valid.
    pub unsafe fn get<'a>(&'a self, base: *mut u8, id: Id) -> &'a T
    where
        Id: 'a,
        Ref: 'a,
    {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &*items.add(id.to_usize()) };
        assert!(item.meta.ref_count > Ref::ZERO);
        unsafe { item.value_ref() }
    }

    /// Release one reference to an item.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn release(&mut self, base: *mut u8, id: Id) {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &mut *items.add(id.to_usize()) };
        assert!(item.meta.ref_count > Ref::ZERO);
        item.meta.ref_count = item.meta.ref_count.wrapping_sub(Ref::ONE);
        if item.meta.ref_count == Ref::ZERO {
            self.living -= 1;
        }
    }

    /// Release `n` references to an item.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn release_multiple(&mut self, base: *mut u8, id: Id, n: Ref) {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);
        assert!(n > Ref::ZERO);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &mut *items.add(id.to_usize()) };
        assert!(item.meta.ref_count >= n);
        item.meta.ref_count = item.meta.ref_count.wrapping_sub(n);

        if item.meta.ref_count == Ref::ZERO {
            self.living -= 1;
        }
    }

    /// Get the reference count for an item by ID.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn ref_count(&self, base: *mut u8, id: Id) -> Ref {
        assert!(id > Id::ZERO);
        assert!(id.to_usize() < self.layout.cap);

        let items = unsafe { self.items.ptr(base) };
        let item = unsafe { &*items.add(id.to_usize()) };
        item.meta.ref_count
    }

    /// Get the current number of non-dead items in the set.
    pub const fn count(&self) -> usize {
        self.living
    }

    /// Return an iterator over the live entries in this set.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation and must
    /// remain valid for the iterator's lifetime.
    pub unsafe fn iterator<'a>(&'a self, base: *mut u8) -> SetIterator<'a, T, Id, Ref>
    where
        Id: 'a,
        Ref: 'a,
    {
        SetIterator {
            items: unsafe { self.items.ptr(base) },
            id: Id::ONE,
            end: self.next_id,
            marker: PhantomData,
        }
    }

    /// Remove a dead item from the table and return its ID for reuse, or
    /// `None` if every ID is live.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    unsafe fn reclaim_dead_id(&mut self, base: *mut u8, ctx: C) -> Option<Id> {
        let items = unsafe { self.items.ptr(base) };

        let mut id = self.free_cursor;
        for _ in 1..self.next_id.to_usize() {
            if id == Id::ZERO || id >= self.next_id {
                id = Id::ONE;
            }
            if unsafe { (*items.add(id.to_usize())).meta.ref_count } == Ref::ZERO {
                unsafe {
                    self.delete_item(base, id, ctx);
                }
                self.free_cursor = id.wrapping_add(Id::ONE);
                return Some(id);
            }
            id = id.wrapping_add(Id::ONE);
        }

        None
    }

    /// Delete an item, removing it from the table and freeing its ID.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    unsafe fn delete_item(&mut self, base: *mut u8, id: Id, ctx: C) {
        let table = unsafe { self.table.ptr(base) };
        let items = unsafe { self.items.ptr(base) };

        let item = unsafe { &*items.add(id.to_usize()) };
        let meta = item.meta;

        // Do nothing if the item already left the table. Its bucket is then
        // the default, but with `table_cap = maxInt(Id) + 1` the default is
        // also a real bucket, so check that the table points back at us.
        if meta.bucket.to_usize() >= self.layout.table_cap
            || unsafe { *table.add(meta.bucket.to_usize()) } != id
        {
            assert_eq!(meta.bucket, Id::MAX);
            return;
        }

        ctx.deleted(unsafe { item.value_ref() });

        self.psl_stats[meta.psl.to_usize()] =
            self.psl_stats[meta.psl.to_usize()].wrapping_sub(Id::ONE);
        unsafe {
            *table.add(meta.bucket.to_usize()) = Id::ZERO;
            items.add(id.to_usize()).write(Item::new_uninit());
        }

        let mut p = meta.bucket;
        let mut n = p.wrapping_add(Id::ONE).bitand(self.layout.table_mask);

        while unsafe { *table.add(n.to_usize()) } != Id::ZERO
            && unsafe { (*items.add((*table.add(n.to_usize())).to_usize())).meta.psl } > Id::ZERO
        {
            let moved_id = unsafe { *table.add(n.to_usize()) };
            let moved = unsafe { &mut *items.add(moved_id.to_usize()) };
            moved.meta.bucket = p;

            self.psl_stats[moved.meta.psl.to_usize()] =
                self.psl_stats[moved.meta.psl.to_usize()].wrapping_sub(Id::ONE);
            moved.meta.psl = moved.meta.psl.wrapping_sub(Id::ONE);
            self.psl_stats[moved.meta.psl.to_usize()] =
                self.psl_stats[moved.meta.psl.to_usize()].wrapping_add(Id::ONE);

            unsafe {
                *table.add(p.to_usize()) = moved_id;
            }
            p = n;
            n = p.wrapping_add(Id::ONE).bitand(self.layout.table_mask);
        }

        while self.max_psl > Id::ZERO && self.psl_stats[self.max_psl.to_usize()] == Id::ZERO {
            self.max_psl = self.max_psl.wrapping_sub(Id::ONE);
        }

        unsafe {
            *table.add(p.to_usize()) = Id::ZERO;
        }
    }

    /// Find an item in the table and return its ID.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn lookup(&self, base: *mut u8, value: &T) -> Option<Id> {
        let ctx = self.context;
        unsafe { self.lookup_context(base, value, ctx) }
    }

    /// Find an item using an explicit context.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    pub unsafe fn lookup_context(&self, base: *mut u8, value: &T, ctx: C) -> Option<Id> {
        // A zero-capacity set has a zero-size table, so probing it would
        // read whatever follows the set in the backing buffer.
        if self.layout.table_cap == 0 {
            return None;
        }

        let table = unsafe { self.table.ptr(base) };
        let items = unsafe { self.items.ptr(base) };

        let hash = ctx.hash(value);

        for i in 0..=self.max_psl.to_usize() {
            let p =
                ((hash.wrapping_add(i as u64)) & self.layout.table_mask.to_usize() as u64) as usize;
            let id = unsafe { *table.add(p) };

            if id == Id::ZERO {
                return None;
            }

            let item = unsafe { &*items.add(id.to_usize()) };

            if item.meta.psl.to_usize() < i {
                return None;
            }

            if item.meta.psl.to_usize() == i
                && item.meta.ref_count > Ref::ZERO
                && ctx.eql(value, unsafe { item.value_ref() })
            {
                return Some(id);
            }
        }

        None
    }

    /// Insert the given value into the hash table with the given ID.
    ///
    /// # Safety
    ///
    /// `base` must be the base pointer for the backing allocation.
    unsafe fn insert(&mut self, base: *mut u8, value: T, new_id: Id, ctx: C) -> Id {
        debug_assert!(unsafe { self.lookup_context(base, &value, ctx) }.is_none());

        let table = unsafe { self.table.ptr(base) };
        let items = unsafe { self.items.ptr(base) };

        let mut new_item = Item::new(value);
        let hash = ctx.hash(unsafe { new_item.value_ref() });

        let mut held_id = new_id;
        let mut held_item: *mut Item<T, Id, Ref> = &mut new_item;
        let mut chosen_id = new_id;

        for i in 0..self.layout.table_cap - 1 {
            let p =
                ((hash.wrapping_add(i as u64)) & self.layout.table_mask.to_usize() as u64) as usize;
            let id = unsafe { *table.add(p) };

            if id == Id::ZERO {
                unsafe {
                    *table.add(p) = held_id;
                }
                unsafe {
                    (*held_item).meta.bucket = Id::from_usize(p);
                }
                let psl = unsafe { (*held_item).meta.psl };
                self.psl_stats[psl.to_usize()] =
                    self.psl_stats[psl.to_usize()].wrapping_add(Id::ONE);
                self.max_psl = self.max_psl.max(psl);
                break;
            }

            let item = unsafe { &mut *items.add(id.to_usize()) };

            // Resurrect a dead item for our value, unless its ID is greater
            // than the one we were given (prefer smaller IDs). Only take its
            // bucket if the held item may displace it anyway.
            if item.meta.ref_count == Ref::ZERO && item.meta.psl <= unsafe { (*held_item).meta.psl }
            {
                ctx.deleted(unsafe { item.value_ref() });

                self.psl_stats[item.meta.psl.to_usize()] =
                    self.psl_stats[item.meta.psl.to_usize()].wrapping_sub(Id::ONE);
                unsafe {
                    std::ptr::write(item, Item::new_uninit());
                }

                if id < new_id {
                    chosen_id = id;
                }

                unsafe {
                    *table.add(p) = held_id;
                }
                unsafe {
                    (*held_item).meta.bucket = Id::from_usize(p);
                }
                let psl = unsafe { (*held_item).meta.psl };
                self.psl_stats[psl.to_usize()] =
                    self.psl_stats[psl.to_usize()].wrapping_add(Id::ONE);
                self.max_psl = self.max_psl.max(psl);
                break;
            }

            let held_psl = unsafe { (*held_item).meta.psl };
            let held_ref = unsafe { (*held_item).meta.ref_count };
            if item.meta.psl < held_psl
                || (item.meta.psl == held_psl && item.meta.ref_count < held_ref)
            {
                unsafe {
                    *table.add(p) = held_id;
                }
                unsafe {
                    (*held_item).meta.bucket = Id::from_usize(p);
                }
                self.psl_stats[held_psl.to_usize()] =
                    self.psl_stats[held_psl.to_usize()].wrapping_add(Id::ONE);
                self.max_psl = self.max_psl.max(held_psl);

                held_id = id;
                held_item = item;
                self.psl_stats[item.meta.psl.to_usize()] =
                    self.psl_stats[item.meta.psl.to_usize()].wrapping_sub(Id::ONE);
            }

            unsafe {
                (*held_item).meta.psl = (*held_item).meta.psl.wrapping_add(Id::ONE);
            }
        }

        let bucket = new_item.meta.bucket;
        unsafe {
            *table.add(bucket.to_usize()) = chosen_id;
            items.add(chosen_id.to_usize()).write(new_item);
        }

        chosen_id
    }
}

/// A live entry returned by [`SetIterator`].
pub struct Entry<'a, T, Id> {
    pub id: Id,
    pub value: &'a T,
}

/// Iterates live entries in ascending ID order.
///
/// Any mutation of the set invalidates the iterator.
pub struct SetIterator<'a, T, Id: SetInt, Ref: SetInt> {
    items: *mut Item<T, Id, Ref>,
    id: Id,
    end: Id,
    marker: PhantomData<&'a T>,
}

impl<'a, T, Id: SetInt + 'a, Ref: SetInt + 'a> std::iter::Iterator for SetIterator<'a, T, Id, Ref> {
    type Item = Entry<'a, T, Id>;

    /// Return the next living entry.
    fn next(&mut self) -> Option<Self::Item> {
        while self.id < self.end {
            let id = self.id;
            self.id = self.id.wrapping_add(Id::ONE);

            let item = unsafe { &*self.items.add(id.to_usize()) };
            if item.meta.ref_count == Ref::ZERO {
                continue;
            }

            return Some(Entry {
                id,
                value: unsafe { item.value_ref() },
            });
        }

        None
    }
}

/// Errors for [`RefCountedSet::add`] and [`RefCountedSet::add_with_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddError {
    /// There is no room for a new item. Grow the set and add items again.
    OutOfMemory,

    /// No ID is free and no dead ID could be reused. The set bookkeeping is
    /// inconsistent. Safe builds panic instead of returning this.
    NeedsRehash,
}

fn align_forward(value: usize, alignment: usize) -> usize {
    debug_assert!(alignment.is_power_of_two());
    (value + alignment - 1) & !(alignment - 1)
}

const fn max_usize(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct IdentityContext;

    impl Context<u32> for IdentityContext {
        fn hash(&self, value: &u32) -> u64 {
            u64::from(*value)
        }

        fn eql(&self, a: &u32, b: &u32) -> bool {
            a == b
        }
    }

    fn test_buffer<T, Id: SetInt, Ref: SetInt>(
        layout: RefCountedSetLayout<T, Id, Ref>,
    ) -> Vec<u64> {
        vec![0u64; layout.total_size.div_ceil(8)]
    }

    #[test]
    fn add_with_id_dead_id_resolving_to_an_existing_value() {
        type TestSet = RefCountedSet<u32, u16, u16, IdentityContext>;

        let layout = TestSet::layout(8);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        // Create a dead item between two live ones so that it can't be
        // reaped by the trim loop in `add`, then release it.
        let live = unsafe { set.add(base, 11).unwrap() };
        let released = unsafe { set.add(base, 22).unwrap() };
        let last = unsafe { set.add(base, 33).unwrap() };
        unsafe { set.release(base, released) };
        assert_eq!(2, set.count());

        // Request the dead ID for a value already live under another ID:
        // resolve to the existing item without changing the living count.
        let resolved = unsafe { set.add_with_id(base, 11, released).unwrap().unwrap() };
        assert_eq!(live, resolved);
        assert_eq!(2, unsafe { set.ref_count(base, live) });
        assert_eq!(2, set.count());

        let mut it = unsafe { set.iterator(base) };
        let mut iterated = 0usize;
        while it.next().is_some() {
            iterated += 1;
        }
        assert_eq!(set.count(), iterated);

        // The dead slot is still reusable for a value that is not in the set.
        assert_eq!(None, unsafe {
            set.add_with_id(base, 44, released).unwrap()
        });
        assert_eq!(1, unsafe { set.ref_count(base, released) });
        assert_eq!(3, set.count());

        let _ = last;
    }

    #[test]
    fn iterator_visits_live_entries_in_id_order() {
        type TestSet = RefCountedSet<u32, u16, u16, IdentityContext>;

        let layout = TestSet::layout(8);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        let first = unsafe { set.add(base, 11).unwrap() };
        let released = unsafe { set.add(base, 22).unwrap() };
        let last = unsafe { set.add(base, 33).unwrap() };
        let _ = unsafe { set.add(base, 11).unwrap() };
        unsafe { set.release(base, released) };

        let mut it = unsafe { set.iterator(base) };

        let first_entry = it.next().unwrap();
        assert_eq!(first, first_entry.id);
        assert_eq!(11, *first_entry.value);

        let last_entry = it.next().unwrap();
        assert_eq!(last, last_entry.id);
        assert_eq!(33, *last_entry.value);

        assert!(it.next().is_none());
    }

    #[test]
    #[allow(clippy::needless_range_loop)]
    fn add_reclaims_dead_ids_in_place_instead_of_needs_rehash() {
        type TestSet = RefCountedSet<u32, u16, u16, IdentityContext>;

        // 3 is the smallest set that can reuse an ID. 5 has an odd number of
        // IDs, so releasing every other one also releases the last and `add`
        // trims it first.
        for requested_cap in [3usize, 5, 16] {
            let layout = TestSet::layout(requested_cap);
            let mut buffer = test_buffer(layout);
            let base = buffer.as_mut_ptr().cast::<u8>();
            let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

            // Hand out every ID. All are live, so `add` must ask to grow.
            let n = layout.cap - 1;
            let mut ids = [0u16; 64];
            for i in 0..n {
                ids[i] = unsafe { set.add(base, (i + 1000) as u32).unwrap() };
            }
            assert_eq!(layout.cap, set.next_id as usize);
            assert_eq!(Err(AddError::OutOfMemory), unsafe { set.add(base, 5000) });

            // Release every other item, starting with the first.
            for i in (0..n).step_by(2) {
                unsafe { set.release(base, ids[i]) };
            }

            // New values reuse dead IDs until 90% of IDs are live.
            let threshold = (layout.cap as f64 * 0.9) as usize;
            let addable = threshold - n / 2;
            let mut new_ids = [0u16; 64];
            for j in 0..addable {
                new_ids[j] = unsafe { set.add(base, (j + 7000) as u32).unwrap() };
            }
            assert_eq!(threshold, set.count());
            for j in 0..addable {
                assert_eq!(Some(new_ids[j]), unsafe {
                    set.lookup(base, &((j + 7000) as u32))
                });
            }
            assert_eq!(Err(AddError::OutOfMemory), unsafe { set.add(base, 9000) });

            // Release and re-add many times so the search wraps around.
            let rounds = 200;
            for round in 0..rounds {
                for j in 0..addable {
                    unsafe { set.release(base, new_ids[j]) };
                }
                for j in 0..addable {
                    new_ids[j] =
                        unsafe { set.add(base, (100_000 + round * 1000 + j) as u32).unwrap() };
                }
            }
            assert_eq!(threshold, set.count());
            assert_eq!(layout.cap, set.next_id as usize);

            for j in 0..addable {
                let value = (100_000 + (rounds - 1) * 1000 + j) as u32;
                assert_eq!(Some(new_ids[j]), unsafe { set.lookup(base, &value) });
                assert_eq!(1, unsafe { set.ref_count(base, new_ids[j]) });
                for k in 0..j {
                    assert_ne!(new_ids[j], new_ids[k]);
                }
            }

            // Items that were never released keep their IDs and references.
            for i in (1..n).step_by(2) {
                assert_eq!(Some(ids[i]), unsafe {
                    set.lookup(base, &((i + 1000) as u32))
                });
                assert_eq!(1, unsafe { set.ref_count(base, ids[i]) });
            }
        }
    }

    #[test]
    fn add_does_not_hide_live_items_behind_a_reaped_dead_item() {
        type TestSet = RefCountedSet<u32, u16, u16, IdentityContext>;

        let layout = TestSet::layout(8);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        // Identity hash: home buckets are value mod table size.
        let a = unsafe { set.add(base, 8).unwrap() };
        let b = unsafe { set.add(base, 16).unwrap() };
        let c = unsafe { set.add(base, 24).unwrap() };

        // The dead item in bucket 1 is in the middle of c's probe sequence.
        unsafe { set.release(base, b) };

        let d = unsafe { set.add(base, 1).unwrap() };
        assert_eq!(3, set.count());
        assert_eq!(Some(a), unsafe { set.lookup(base, &8) });
        assert_eq!(Some(c), unsafe { set.lookup(base, &24) });
        assert_eq!(Some(d), unsafe { set.lookup(base, &1) });

        assert_eq!(c, unsafe { set.add(base, 24).unwrap() });
        assert_eq!(2, unsafe { set.ref_count(base, c) });
        assert_eq!(3, set.count());
    }

    #[test]
    fn deleting_a_reaped_item_when_the_default_bucket_is_a_real_bucket() {
        // A u8 ID with 256 buckets has the same shape as the page style set
        // at maximum capacity: maxInt(Id) is both the default bucket of an
        // out-of-table item and the last bucket.
        type TestSet = RefCountedSet<u32, u8, u16, IdentityContext>;

        let layout = TestSet::layout(255);
        assert_eq!(256, layout.table_cap);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        // A live item in the last bucket.
        let last = unsafe { set.add(base, 255).unwrap() };
        let a = unsafe { set.add(base, 10).unwrap() };
        let b = unsafe { set.add(base, 20).unwrap() };
        unsafe {
            set.release(base, a);
            set.release(base, b);
        }

        // Reuse a's ID for a value whose home is b's bucket. `insert` reaps
        // b on the way but keeps a's ID, so b is out of the table.
        assert_eq!(None, unsafe { set.add_with_id(base, 20 + 256, a).unwrap() });

        // b is the last ID, so this add trims it, which must not touch the
        // last bucket.
        let c = unsafe { set.add(base, 30).unwrap() };
        assert_eq!(b, c);
        assert_eq!(Some(last), unsafe { set.lookup(base, &255) });
        assert_eq!(Some(a), unsafe { set.lookup(base, &(20 + 256)) });
        assert_eq!(Some(c), unsafe { set.lookup(base, &30) });
        assert_eq!(3, set.count());
    }

    #[test]
    fn add_reclaims_a_reaped_item_when_the_default_bucket_is_a_real_bucket() {
        type TestSet = RefCountedSet<u32, u8, u16, IdentityContext>;

        let layout = TestSet::layout(255);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        // Hand out every ID. ID n gets value n + 48, so they fill buckets 49
        // through 255 in order and the last ID is in the last bucket.
        let n = layout.cap - 1;
        for id in 1..=n {
            assert_eq!(id as u8, unsafe {
                set.add(base, (id + 48) as u32).unwrap()
            });
        }

        // Release IDs 1 through 22, enough to allow reuse.
        for id in 1..=22 {
            unsafe { set.release(base, id as u8) };
        }

        // Reclaims ID 1. Its home is ID 2's bucket, so `insert` reaps ID 2
        // on the way and leaves it out of the table.
        assert_eq!(1, unsafe { set.add(base, 50 + 256).unwrap() });

        // Reclaims ID 2, which must not touch the last bucket.
        assert_eq!(2, unsafe { set.add(base, 5).unwrap() });
        assert_eq!(Some(n as u8), unsafe {
            set.lookup(base, &((n + 48) as u32))
        });
        assert_eq!(Some(1), unsafe { set.lookup(base, &(50 + 256)) });
        assert_eq!(Some(2), unsafe { set.lookup(base, &5) });
        assert_eq!(n - 20, set.count());
    }

    #[test]
    fn add_reclaims_the_dead_id_that_insert_passed_over() {
        type TestSet = RefCountedSet<u32, u16, u16, IdentityContext>;

        let layout = TestSet::layout(16);
        let mut buffer = test_buffer(layout);
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut set = unsafe { TestSet::init(OffsetBuf::init(base), layout, IdentityContext) };

        // Hand out every ID. ID n gets value n, so it sits in bucket n.
        let n = layout.cap - 1;
        for id in 1..=n {
            assert_eq!(id as u16, unsafe { set.add(base, id as u32).unwrap() });
        }

        // Reclaim ID 9, which moves the search past it.
        unsafe {
            set.release(base, 9);
            set.release(base, 10);
        }
        assert_eq!(9, unsafe { set.add(base, 13).unwrap() });

        // The search reclaims ID 10, but the new value's home is ID 3's
        // bucket, so `insert` reaps ID 3 and uses that smaller ID instead.
        unsafe { set.release(base, 3) };
        assert_eq!(3, unsafe { set.add(base, 3 + 16).unwrap() });

        // ID 10 is still dead, so the next reclaim takes it rather than ID 5,
        // which died later.
        unsafe { set.release(base, 5) };
        assert_eq!(10, unsafe { set.add(base, 14).unwrap() });

        assert_eq!(Some(9), unsafe { set.lookup(base, &13) });
        assert_eq!(Some(3), unsafe { set.lookup(base, &(3 + 16)) });
        assert_eq!(Some(10), unsafe { set.lookup(base, &14) });
        assert_eq!(None, unsafe { set.lookup(base, &5) });
        assert_eq!(n - 1, set.count());
    }
}
