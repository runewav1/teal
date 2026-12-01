//! A fork of the Zig standard library `HashMap` tuned for the terminal page
//! representation.
//!
//! The main goal is to use offsets rather than full pointers so that the
//! entire backing allocation can be copied around while the map keeps
//! working. For serialization/deserialization the map can also be created and
//! re-attached from precomputed offsets. Finally, the memory required for a
//! given key/value type and capacity is exposed so a page can pack a map into
//! its single large allocation.
//!
//! Like the Zig original, removal uses backward-shift deletion (Knuth vol. 3,
//! section 6.4, algorithm R) rather than tombstones. A fixed-capacity map
//! cannot outgrow tombstone buildup, so backward-shift deletion restores the
//! table after every removal to the state it would be in had the removed key
//! never been inserted.
//!
//! Pointer stability: insertion never moves existing entries, but removal may
//! move *other* entries within a probe cluster. Any key or value pointers
//! previously returned by the map are invalidated by any removal.
//!
//! This is a port of `src/terminal/hash_map.zig`.

use std::marker::PhantomData;
use std::mem::{align_of, size_of};

use super::size::{Offset, OffsetBuf};
use super::wyhash::hash as wyhash;

/// The default allows every raw slot to be occupied. Callers whose maps see
/// removal-heavy churn should choose a lower value to bound probe lengths.
pub const DEFAULT_MAX_LOAD_PERCENTAGE: u8 = 100;

/// An automatic context for maps whose keys implement [`WyHashKey`] and [`Eq`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoContext;

/// Behavior used by a [`HashMapUnmanaged`] to hash and compare keys.
pub trait HashMapContext<K> {
    /// Return the 64-bit hash for a key.
    fn hash(&self, key: &K) -> u64;

    /// Return true if the two keys are equal.
    fn eql(&self, a: &K, b: &K) -> bool;
}

/// Keys that have a unique representation and can be hashed exactly like
/// Ghostty's `AutoContext`.
///
/// Ghostty hashes such keys with
/// `std.hash.Wyhash.hash(0, std.mem.asBytes(&key))`, so the key's
/// native-endian bytes are the whole hash input.
pub trait WyHashKey {
    /// Return the Wyhash of the key's raw representation.
    fn wyhash(&self) -> u64;
}

macro_rules! impl_wyhash_key_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl WyHashKey for $ty {
                fn wyhash(&self) -> u64 {
                    wyhash(0, &self.to_ne_bytes())
                }
            }
        )*
    };
}

impl_wyhash_key_int!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize,
);

impl<T> WyHashKey for Offset<T> {
    fn wyhash(&self) -> u64 {
        // `Offset` is a packed struct over `OffsetInt` (`u32`), so its unique
        // representation is exactly the four offset bytes.
        wyhash(0, &self.offset.to_ne_bytes())
    }
}

impl<K: WyHashKey + Eq> HashMapContext<K> for AutoContext {
    fn hash(&self, key: &K) -> u64 {
        key.wyhash()
    }

    fn eql(&self, a: &K, b: &K) -> bool {
        a == b
    }
}

/// A map that stores offsets rather than pointers, making it possible to move
/// the backing memory around without invalidating the map.
pub struct OffsetHashMap<K, V, C, const MAX_LOAD: u8> {
    /// The slot metadata in the backing memory. The map's size counter sits
    /// immediately before it (see [`HashMapUnmanaged::header`]).
    pub metadata: Offset<Metadata>,

    /// The key and value arrays in the backing memory.
    pub keys: Offset<K>,
    pub values: Offset<V>,

    /// The number of slots. This never changes after init, so it is kept here
    /// rather than in the backing memory.
    pub capacity: u32,

    /// The context is compile-time only; it is supplied when re-attaching the
    /// map to its backing memory with [`OffsetHashMap::map`].
    marker: PhantomData<fn() -> C>,
}

/// An automatically-contextualized [`OffsetHashMap`].
pub type AutoOffsetHashMap<K, V, const MAX_LOAD: u8> = OffsetHashMap<K, V, AutoContext, MAX_LOAD>;

impl<K, V, C, const MAX_LOAD: u8> Clone for OffsetHashMap<K, V, C, MAX_LOAD> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, V, C, const MAX_LOAD: u8> Copy for OffsetHashMap<K, V, C, MAX_LOAD> {}

impl<K, V, C, const MAX_LOAD: u8> OffsetHashMap<K, V, C, MAX_LOAD> {
    /// The alignment that the base pointer must have.
    pub const BASE_ALIGN: usize = base_align_for::<K, V>();

    /// Return the total size of the backing memory required for a map with
    /// the given capacity. The base pointer must also be aligned to
    /// [`OffsetHashMap::BASE_ALIGN`].
    pub fn layout(cap: u32) -> Layout {
        layout_for_size::<K, V, MAX_LOAD>(cap)
    }

    /// Initialize the offset map over the given backing memory.
    ///
    /// The backing memory must be aligned to [`OffsetHashMap::BASE_ALIGN`].
    /// A zero-filled buffer is already a valid empty map; this only writes
    /// the metadata because the caller may not have zeroed it.
    pub fn init(buf: OffsetBuf, l: Layout) -> Self {
        debug_assert_eq!(buf.start() as usize % Self::BASE_ALIGN, 0);

        let self_ = Self {
            metadata: buf.member(l.metadata_start),
            keys: buf.member(l.keys_start),
            values: buf.member(l.vals_start),
            capacity: l.capacity,
            marker: PhantomData,
        };

        unsafe {
            std::ptr::write_bytes(self_.metadata.ptr(buf.base()), 0, l.capacity as usize);
            // Zero the size counter that lives immediately before the
            // metadata.
            (buf.start() as *mut Header).write(Header { size: 0 });
        }

        self_
    }

    /// Like [`OffsetHashMap::init`], but for memory the caller guarantees is
    /// already zero-filled. This writes nothing: an all-zero metadata byte is
    /// a free slot and a zero header is an empty map.
    pub fn init_assume_zeroed(buf: OffsetBuf, l: Layout) -> Self {
        debug_assert_eq!(buf.start() as usize % Self::BASE_ALIGN, 0);

        Self {
            metadata: buf.member(l.metadata_start),
            keys: buf.member(l.keys_start),
            values: buf.member(l.vals_start),
            capacity: l.capacity,
            marker: PhantomData,
        }
    }

    /// Return a pointer-based map from a base pointer.
    ///
    /// # Safety
    ///
    /// `base` must point to the start of the backing allocation this map was
    /// initialized within, and the memory must not be aliased mutably while
    /// the returned map is in use.
    pub unsafe fn map(&self, base: *mut u8, context: C) -> HashMapUnmanaged<K, V, C, MAX_LOAD> {
        unsafe {
            HashMapUnmanaged {
                metadata: self.metadata.ptr(base),
                keys: self.keys.ptr(base),
                values: self.values.ptr(base),
                cap: self.capacity,
                context,
            }
        }
    }
}

/// Metadata for a slot. It can be in two states: free or used. The used state
/// additionally holds 7 bits of the slot's key hash, which disambiguates
/// entries without calling the equality function.
///
/// A free slot is the all-zero byte; the used bit is the most significant bit
/// and the fingerprint occupies the low 7 bits.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Metadata(u8);

impl Metadata {
    const USED: u8 = 0x80;
    const FINGERPRINT: u8 = 0x7f;

    /// The all-zero (free) metadata byte.
    pub const FREE: Self = Self(0);

    /// Return true if the slot holds an entry.
    pub const fn is_used(self) -> bool {
        self.0 & Self::USED != 0
    }

    /// Return true if the slot is free.
    ///
    /// A free slot is always the all-zero byte, so this compares the whole
    /// byte rather than just testing the used bit.
    pub const fn is_free(self) -> bool {
        self.0 == 0
    }

    /// Return the 7-bit fingerprint for this slot.
    pub const fn fingerprint(self) -> u8 {
        self.0 & Self::FINGERPRINT
    }

    /// Take the 7 highest bits of a 64-bit hash as the fingerprint.
    pub const fn take_fingerprint(hash: u64) -> u8 {
        (hash >> (u64::BITS as u64 - 7)) as u8
    }

    /// Mark the slot used with the given fingerprint.
    pub const fn fill(&mut self, fingerprint: u8) {
        self.0 = (fingerprint & Self::FINGERPRINT) | Self::USED;
    }
}

/// The part of the map's state that changes after init. It lives in the
/// backing buffer, immediately before the metadata.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Header {
    size: u32,
}

/// The memory layout for the underlying buffer for a given capacity. All
/// offsets are from the start of the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The total size of the buffer required. The buffer is expected to be
    /// aligned to the map's base alignment.
    pub total_size: usize,

    /// The offset to the start of the slot metadata. The header occupies the
    /// bytes before it.
    pub metadata_start: usize,

    /// The offset to the start of the keys data.
    pub keys_start: usize,

    /// The offset to the start of the values data.
    pub vals_start: usize,

    /// The capacity that was used to calculate this layout.
    pub capacity: u32,
}

/// A live entry of a map.
#[derive(Debug, Clone, Copy)]
pub struct Entry<K, V> {
    pub key_ptr: *mut K,
    pub value_ptr: *mut V,
}

/// A key/value pair copied out of the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KV<K, V> {
    pub key: K,
    pub value: V,
}

/// The result of [`HashMapUnmanaged::get_or_put`].
#[derive(Debug, Clone, Copy)]
pub struct GetOrPutResult<K, V> {
    pub key_ptr: *mut K,
    pub value_ptr: *mut V,
    pub found_existing: bool,
}

/// Errors returned by map operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// The fixed-capacity map has no room for another entry. The caller must
    /// grow the backing memory and rebuild the map.
    OutOfMemory,
}

/// A pointer-based map view over a fixed-capacity backing buffer.
///
/// The view is created with [`OffsetHashMap::map`]; it stores raw pointers to
/// one contiguous allocation, so it must not outlive that allocation.
pub struct HashMapUnmanaged<K, V, C, const MAX_LOAD: u8> {
    /// Pointer to the slot metadata. The header sits right before it.
    metadata: *mut Metadata,

    /// The key and value arrays.
    keys: *mut K,
    values: *mut V,

    /// The number of slots. Always zero or a power of two.
    cap: u32,

    /// Hashing and equality behavior.
    context: C,
}

/// An automatically-contextualized [`HashMapUnmanaged`].
pub type AutoHashMapUnmanaged<K, V, const MAX_LOAD: u8> =
    HashMapUnmanaged<K, V, AutoContext, MAX_LOAD>;

const fn key_align<K>() -> usize {
    if size_of::<K>() == 0 {
        1
    } else {
        align_of::<K>()
    }
}

const fn val_align<V>() -> usize {
    if size_of::<V>() == 0 {
        1
    } else {
        align_of::<V>()
    }
}
const fn max_usize(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

/// The alignment required for the base of a map's backing buffer.
pub const fn base_align_for<K, V>() -> usize {
    max_usize(
        align_of::<Header>(),
        max_usize(key_align::<K>(), val_align::<V>()),
    )
}

fn align_forward(value: usize, alignment: usize) -> usize {
    debug_assert!(alignment.is_power_of_two());
    (value + alignment - 1) & !(alignment - 1)
}

/// Return the memory layout for a buffer with the given raw slot capacity.
///
/// The capacity must be zero or a power of two. The actual size may fit more
/// than the given capacity for [`layout_for_size`], which rounds up.
pub fn layout_for_capacity<K, V, const MAX_LOAD: u8>(new_capacity: u32) -> Layout {
    debug_assert!(MAX_LOAD > 0 && MAX_LOAD <= 100);
    debug_assert!(new_capacity == 0 || new_capacity.is_power_of_two());

    // Cast to usize to prevent overflow in size calculations.
    let cap = new_capacity as usize;

    let meta_start = size_of::<Header>();
    let meta_end = meta_start + cap * size_of::<Metadata>();
    let keys_start = align_forward(meta_end, key_align::<K>());
    let keys_end = keys_start + cap * size_of::<K>();
    let vals_start = align_forward(keys_end, val_align::<V>());
    let vals_end = vals_start + cap * size_of::<V>();
    let total_size = align_forward(vals_end, base_align_for::<K, V>());

    Layout {
        total_size,
        metadata_start: meta_start,
        keys_start,
        vals_start,
        capacity: new_capacity,
    }
}

/// Return a layout with enough raw slots to hold `new_size` entries at the
/// configured maximum load factor.
pub fn layout_for_size<K, V, const MAX_LOAD: u8>(new_size: u32) -> Layout {
    debug_assert!(MAX_LOAD > 0 && MAX_LOAD <= 100);

    if new_size == 0 {
        return layout_for_capacity::<K, V, MAX_LOAD>(0);
    }

    // Scale the requested number of entries up to the raw slot count
    // required by the load factor. Widen first so the multiplication cannot
    // overflow the 32-bit size type.
    let minimum_capacity = (u64::from(new_size) * 100).div_ceil(u64::from(MAX_LOAD));

    // Capacities must be powers of two, so the largest capacity that fits in
    // the size type is the highest bit rather than `MAX`.
    let max_capacity = 1u64 << (u32::BITS - 1);
    if minimum_capacity > max_capacity {
        return layout_for_capacity::<K, V, MAX_LOAD>(max_capacity as u32);
    }

    // Linear probing uses a mask for wraparound, which requires the final raw
    // capacity to be rounded up to a power of two.
    let raw_capacity = minimum_capacity.next_power_of_two();
    layout_for_capacity::<K, V, MAX_LOAD>(raw_capacity as u32)
}

impl<K, V, C, const MAX_LOAD: u8> HashMapUnmanaged<K, V, C, MAX_LOAD> {
    /// The alignment that the base pointer must have.
    pub const BASE_ALIGN: usize = base_align_for::<K, V>();

    /// Return the memory layout for the given raw capacity.
    pub fn layout_for_capacity(cap: u32) -> Layout {
        layout_for_capacity::<K, V, MAX_LOAD>(cap)
    }

    /// Return a layout with enough raw slots for `size` entries.
    pub fn layout_for_size(size: u32) -> Layout {
        layout_for_size::<K, V, MAX_LOAD>(size)
    }
}

impl<K, V, C, const MAX_LOAD: u8> HashMapUnmanaged<K, V, C, MAX_LOAD>
where
    C: HashMapContext<K>,
{
    /// Initialize a map over the given backing memory.
    pub fn init(buf: OffsetBuf, layout: Layout, context: C) -> Self {
        debug_assert_eq!(buf.start() as usize % Self::BASE_ALIGN, 0);
        debug_assert!(MAX_LOAD > 0 && MAX_LOAD <= 100);

        let mut self_ = Self::init_assume_zeroed(buf, layout, context);
        self_.clear_retaining_capacity();
        self_
    }

    /// Like [`HashMapUnmanaged::init`], but for memory the caller guarantees
    /// is already zero-filled. Nothing is written: an all-zero metadata byte
    /// is a free slot and a zero header is an empty map.
    pub fn init_assume_zeroed(buf: OffsetBuf, layout: Layout, context: C) -> Self {
        debug_assert_eq!(buf.start() as usize % Self::BASE_ALIGN, 0);

        unsafe {
            Self {
                metadata: buf.member(layout.metadata_start).ptr(buf.base()),
                keys: buf.member(layout.keys_start).ptr(buf.base()),
                values: buf.member(layout.vals_start).ptr(buf.base()),
                cap: layout.capacity,
                context,
            }
        }
    }

    /// Return a mutable reference to this map's hashing context.
    pub const fn context(&self) -> &C {
        &self.context
    }
}

impl<K, V, C, const MAX_LOAD: u8> HashMapUnmanaged<K, V, C, MAX_LOAD> {
    /// Return the number of entries in the map.
    pub fn count(&self) -> u32 {
        unsafe { (*self.header()).size }
    }

    /// Return the number of raw slots in the map.
    pub const fn capacity(&self) -> u32 {
        self.cap
    }

    /// Maximum number of entries the map will hold. This is less than
    /// `capacity` when the max load percentage is below 100, which keeps free
    /// slots in every probe chain and bounds probe lengths.
    pub fn max_load(&self) -> u32 {
        max_load_for_capacity::<MAX_LOAD>(self.cap)
    }

    fn set_size(&mut self, size: u32) {
        unsafe {
            (*self.header()).size = size;
        }
    }

    const fn header(&self) -> *mut Header {
        // The header lives immediately before the metadata.
        unsafe { (self.metadata as *mut u8).sub(size_of::<Header>()) as *mut Header }
    }

    /// Return an iterator over the map's entries.
    pub const fn iterator(&mut self) -> MapIterator<'_, K, V, C, MAX_LOAD> {
        MapIterator {
            map: self,
            index: 0,
        }
    }

    /// Return an iterator over the map's keys.
    pub const fn key_iterator(&mut self) -> FieldIterator<K> {
        FieldIterator {
            len: self.cap as usize,
            metadata: self.metadata.cast_const(),
            items: self.keys,
        }
    }

    /// Return an iterator over the map's values.
    pub const fn value_iterator(&mut self) -> FieldIterator<V> {
        FieldIterator {
            len: self.cap as usize,
            metadata: self.metadata.cast_const(),
            items: self.values,
        }
    }

    /// Remove all entries but keep the current capacity.
    pub fn clear_retaining_capacity(&mut self) {
        unsafe {
            std::ptr::write_bytes(self.metadata, 0, self.cap as usize);
        }
        self.set_size(0);
    }
}

impl<K, V, C, const MAX_LOAD: u8> HashMapUnmanaged<K, V, C, MAX_LOAD>
where
    C: HashMapContext<K>,
{
    /// Insert an entry, asserting that its key is not already present.
    pub fn put_no_clobber(&mut self, key: K, value: V) -> Result<(), MapError> {
        debug_assert!(!self.contains(&key));
        self.check_capacity(1)?;
        self.put_assume_capacity_no_clobber(key, value);
        Ok(())
    }

    /// Insert an entry, asserting that its key is not already present and
    /// that no allocation is needed.
    pub fn put_assume_capacity_no_clobber(&mut self, key: K, value: V) {
        debug_assert!(!self.contains(&key));

        // A free slot must exist for the probe below to terminate.
        debug_assert!(self.count() < self.cap);

        let hash = self.context.hash(&key);
        let mask = self.cap.wrapping_sub(1);
        let mut idx = (hash & u64::from(mask)) as usize;

        while unsafe { (*self.metadata.add(idx)).is_used() } {
            idx = (idx + 1) & mask as usize;
        }

        unsafe {
            (*self.metadata.add(idx)).fill(Metadata::take_fingerprint(hash));
            self.keys.add(idx).write(key);
            self.values.add(idx).write(value);
        }
        self.set_size(self.count() + 1);
    }

    /// Insert or update an entry without checking capacity, clobbering any
    /// existing value for the key.
    pub fn put_assume_capacity(&mut self, key: K, value: V) {
        let (idx, found) = self.get_or_put_assume_capacity_slot(&key);
        unsafe {
            if !found {
                self.keys.add(idx).write(key);
            }
            self.values.add(idx).write(value);
        }
    }

    /// Insert or update an entry, returning the previous pair if the key was
    /// already present.
    pub fn fetch_put(&mut self, key: K, value: V) -> Result<Option<KV<K, V>>, MapError> {
        let gop = self.get_or_put(key)?;
        let result = if gop.found_existing {
            unsafe {
                Some(KV {
                    key: std::ptr::read(gop.key_ptr),
                    value: std::ptr::read(gop.value_ptr),
                })
            }
        } else {
            None
        };
        unsafe { gop.value_ptr.write(value) };
        Ok(result)
    }

    /// Insert or update an entry without checking capacity, returning the
    /// previous pair if the key was already present.
    pub fn fetch_put_assume_capacity(&mut self, key: K, value: V) -> Option<KV<K, V>> {
        let gop = self.get_or_put_assume_capacity(key);
        let result = if gop.found_existing {
            unsafe {
                Some(KV {
                    key: std::ptr::read(gop.key_ptr),
                    value: std::ptr::read(gop.value_ptr),
                })
            }
        } else {
            None
        };
        unsafe { gop.value_ptr.write(value) };
        result
    }

    /// Remove an entry and return it if present.
    pub fn fetch_remove(&mut self, key: &K) -> Option<KV<K, V>> {
        let idx = self.get_index(key)?;
        let result = unsafe {
            KV {
                key: std::ptr::read(self.keys.add(idx)),
                value: std::ptr::read(self.values.add(idx)),
            }
        };
        self.remove_by_index(idx);
        Some(result)
    }

    /// Find the index containing the data for the given key.
    fn get_index(&self, key: &K) -> Option<usize> {
        if self.count() == 0 {
            return None;
        }

        let hash = self.context.hash(key);
        let mask = self.cap.wrapping_sub(1);
        let fingerprint = Metadata::take_fingerprint(hash);

        // Don't loop indefinitely when there are no free slots.
        let mut limit = self.cap;
        let mut idx = (hash & u64::from(mask)) as usize;

        while !unsafe { (*self.metadata.add(idx)).is_free() } && limit != 0 {
            let meta = unsafe { *self.metadata.add(idx) };
            if meta.is_used() && meta.fingerprint() == fingerprint {
                let test_key = unsafe { &*self.keys.add(idx) };
                if self.context.eql(key, test_key) {
                    return Some(idx);
                }
            }

            limit -= 1;
            idx = (idx + 1) & mask as usize;
        }

        None
    }

    /// Return the entry for the given key.
    pub fn get_entry(&mut self, key: &K) -> Option<Entry<K, V>> {
        let idx = self.get_index(key)?;
        unsafe {
            Some(Entry {
                key_ptr: self.keys.add(idx),
                value_ptr: self.values.add(idx),
            })
        }
    }

    /// Insert an entry if its key is absent, otherwise update the value.
    pub fn put(&mut self, key: K, value: V) -> Result<(), MapError> {
        let result = self.get_or_put(key)?;
        unsafe { result.value_ptr.write(value) };
        Ok(())
    }

    /// Get a pointer to the actual key associated with the lookup key.
    pub fn get_key_ptr(&mut self, key: &K) -> Option<*mut K> {
        let idx = self.get_index(key)?;
        Some(unsafe { self.keys.add(idx) })
    }

    /// Get a copy of the actual key associated with the lookup key.
    pub fn get_key(&self, key: &K) -> Option<K>
    where
        K: Copy,
    {
        let idx = self.get_index(key)?;
        Some(unsafe { *self.keys.add(idx) })
    }

    /// Get a pointer to the value associated with the key.
    pub fn get_ptr(&mut self, key: &K) -> Option<*mut V> {
        let idx = self.get_index(key)?;
        Some(unsafe { self.values.add(idx) })
    }

    /// Get a copy of the value associated with the key.
    pub fn get(&self, key: &K) -> Option<V>
    where
        V: Copy,
    {
        let idx = self.get_index(key)?;
        Some(unsafe { *self.values.add(idx) })
    }

    /// Get an entry for the key, inserting a blank one if it is absent.
    pub fn get_or_put(&mut self, key: K) -> Result<GetOrPutResult<K, V>, MapError> {
        let (idx, found) = self.get_or_put_slot(&key)?;
        if !found {
            unsafe { self.keys.add(idx).write(key) };
        }
        unsafe {
            Ok(GetOrPutResult {
                key_ptr: self.keys.add(idx),
                value_ptr: self.values.add(idx),
                found_existing: found,
            })
        }
    }

    /// Get an entry for the key, inserting a blank one if it is absent. The
    /// caller must have already checked capacity for one new entry.
    pub fn get_or_put_assume_capacity(&mut self, key: K) -> GetOrPutResult<K, V> {
        let (idx, found) = self.get_or_put_assume_capacity_slot(&key);
        if !found {
            unsafe { self.keys.add(idx).write(key) };
        }
        unsafe {
            GetOrPutResult {
                key_ptr: self.keys.add(idx),
                value_ptr: self.values.add(idx),
                found_existing: found,
            }
        }
    }

    /// Get an entry for the key, inserting `value` if it is absent.
    pub fn get_or_put_value(&mut self, key: K, value: V) -> Result<Entry<K, V>, MapError> {
        let (idx, found) = self.get_or_put_slot(&key)?;
        if !found {
            unsafe {
                self.keys.add(idx).write(key);
                self.values.add(idx).write(value);
            }
        }
        unsafe {
            Ok(Entry {
                key_ptr: self.keys.add(idx),
                value_ptr: self.values.add(idx),
            })
        }
    }

    /// Find the slot for `key` and make sure the map has room for it,
    /// returning the slot index and whether the key was already present.
    fn get_or_put_slot(&mut self, key: &K) -> Result<(usize, bool), MapError> {
        match self.check_capacity(1) {
            Ok(()) => Ok(self.get_or_put_assume_capacity_slot(key)),
            Err(err) => {
                // The map is full. Try to do the lookup anyway; if we find an
                // existing item we can return it, otherwise report the error.
                let Some(index) = self.get_index(key) else {
                    return Err(err);
                };
                Ok((index, true))
            }
        }
    }

    /// Find or create the slot for `key`. The caller must have already
    /// checked capacity for one new entry. This marks a new slot used and
    /// bumps the entry count, but leaves the key and value uninitialized.
    fn get_or_put_assume_capacity_slot(&mut self, key: &K) -> (usize, bool) {
        let hash = self.context.hash(key);
        let mask = self.cap.wrapping_sub(1);
        let fingerprint = Metadata::take_fingerprint(hash);
        let mut limit = self.cap;
        let mut idx = (hash & u64::from(mask)) as usize;

        while !(unsafe { (*self.metadata.add(idx)).is_free() }) && limit != 0 {
            let meta = unsafe { *self.metadata.add(idx) };
            if meta.is_used() && meta.fingerprint() == fingerprint {
                let test_key = unsafe { &*self.keys.add(idx) };
                if self.context.eql(key, test_key) {
                    return (idx, true);
                }
            }

            limit -= 1;
            idx = (idx + 1) & mask as usize;
        }

        // The caller guaranteed capacity for at least one new entry, so the
        // probe must have ended at a free slot.
        debug_assert!(unsafe { (*self.metadata.add(idx)).is_free() });

        unsafe {
            (*self.metadata.add(idx)).fill(fingerprint);
        }
        self.set_size(self.count() + 1);

        (idx, false)
    }

    /// Return true if the map contains the key.
    pub fn contains(&self, key: &K) -> bool {
        self.get_index(key).is_some()
    }

    /// Remove the entry at `idx` using backward-shift deletion.
    ///
    /// Rather than marking the slot with a tombstone, this restores the table
    /// to the state it would be in had the removed key never been inserted.
    /// Any entry whose probe sequence passes over the hole is moved into it,
    /// which moves the hole further along the cluster, until the cluster ends
    /// at a free slot.
    fn remove_by_index(&mut self, idx: usize) {
        let mask = self.cap.wrapping_sub(1) as usize;
        let ctx = &self.context;

        // A completely full table has no free slot to terminate the scan, so
        // bound it to one full cycle.
        let mut hole = idx;
        let mut j = idx;
        let mut limit = self.cap.wrapping_sub(1);
        while limit != 0 {
            j = (j + 1) & mask;
            if unsafe { (*self.metadata.add(j)).is_free() } {
                break;
            }

            // The entry at `j` may move into the hole only if the hole lies on
            // its probe path, i.e. cyclically within [home, j).
            let home = (ctx.hash(unsafe { &*self.keys.add(j) }) & mask as u64) as usize;
            if hole.wrapping_sub(home) & mask < j.wrapping_sub(home) & mask {
                unsafe {
                    let meta = *self.metadata.add(j);
                    *self.metadata.add(hole) = meta;
                    let key = std::ptr::read(self.keys.add(j));
                    self.keys.add(hole).write(key);
                    let value = std::ptr::read(self.values.add(j));
                    self.values.add(hole).write(value);
                }
                hole = j;
            }

            limit -= 1;
        }

        unsafe {
            *self.metadata.add(hole) = Metadata::FREE;
        }
        self.set_size(self.count() - 1);
    }

    /// Remove an entry if present, returning true if it was removed.
    pub fn remove(&mut self, key: &K) -> bool {
        let Some(idx) = self.get_index(key) else {
            return false;
        };
        self.remove_by_index(idx);
        true
    }

    /// Remove the entry whose key is pointed to by `key_ptr`.
    ///
    /// `key_ptr` is assumed to be a valid pointer to a key present in the map.
    pub fn remove_by_ptr(&mut self, key_ptr: *mut K) {
        // If the key type is zero-sized there is at most one item in the map,
        // which is assumed to exist and to be at index 0.
        let idx = if size_of::<K>() > 0 {
            (key_ptr as usize - self.keys as usize) / size_of::<K>()
        } else {
            0
        };

        self.remove_by_index(idx);
    }

    /// Ensure the map can hold `new_size` total entries.
    pub fn ensure_total_capacity(&mut self, new_size: u32) -> Result<(), MapError> {
        if new_size > self.count() {
            self.check_capacity(new_size - self.count())?;
        }
        Ok(())
    }

    /// Ensure the map can hold `additional_size` more entries.
    pub fn ensure_unused_capacity(&mut self, additional_size: u32) -> Result<(), MapError> {
        self.ensure_total_capacity(self.count() + additional_size)
    }

    /// Return an error if the map cannot hold `new_count` more entries.
    fn check_capacity(&self, new_count: u32) -> Result<(), MapError> {
        let available = self.max_load().saturating_sub(self.count());
        if new_count > available {
            return Err(MapError::OutOfMemory);
        }
        Ok(())
    }
}

fn max_load_for_capacity<const MAX_LOAD: u8>(cap: u32) -> u32 {
    if cap == 0 {
        return 0;
    }
    ((u64::from(cap) * u64::from(MAX_LOAD)) / 100) as u32
}

/// Iterates the entries of the map in slot order.
///
/// Any mutation of the map invalidates the iterator: removal may move entries
/// across the iteration cursor.
pub struct MapIterator<'a, K, V, C, const MAX_LOAD: u8> {
    map: &'a mut HashMapUnmanaged<K, V, C, MAX_LOAD>,
    index: u32,
}

impl<K, V, C, const MAX_LOAD: u8> Iterator for MapIterator<'_, K, V, C, MAX_LOAD> {
    type Item = Entry<K, V>;

    fn next(&mut self) -> Option<Self::Item> {
        debug_assert!(self.index <= self.map.cap);
        if self.map.count() == 0 {
            return None;
        }

        let end = self.map.cap;
        while self.index < end {
            let i = self.index as usize;
            self.index += 1;

            if unsafe { (*self.map.metadata.add(i)).is_used() } {
                return Some(unsafe {
                    Entry {
                        key_ptr: self.map.keys.add(i),
                        value_ptr: self.map.values.add(i),
                    }
                });
            }
        }

        None
    }
}

/// Iterates one field (key or value) of a map.
pub struct FieldIterator<T> {
    len: usize,
    metadata: *const Metadata,
    items: *mut T,
}

impl<T> Iterator for FieldIterator<T> {
    type Item = *mut T;

    fn next(&mut self) -> Option<Self::Item> {
        while self.len > 0 {
            self.len -= 1;
            let used = unsafe { (*self.metadata).is_used() };
            let item = self.items;
            unsafe {
                self.metadata = self.metadata.add(1);
                self.items = self.items.add(1);
            }
            if used {
                return Some(item);
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Convert an iterator over `Entry` into the sum of its keys.
    fn sum_keys<K: Copy + Into<u64>, V, C, const MAX_LOAD: u8>(
        map: &mut HashMapUnmanaged<K, V, C, MAX_LOAD>,
    ) -> u64 {
        let mut sum = 0u64;
        for entry in map.iterator() {
            let key: K = unsafe { *entry.key_ptr };
            sum += key.into();
        }
        sum
    }

    fn test_buffer(layout: Layout) -> Vec<u64> {
        vec![0u64; layout.total_size.div_ceil(8)]
    }

    /// Verify the canonical placement invariant that backward-shift deletion
    /// maintains: every used entry is reachable from its home slot without
    /// crossing a free slot.
    fn expect_canonical<K, V, C, const MAX_LOAD: u8>(map: &HashMapUnmanaged<K, V, C, MAX_LOAD>)
    where
        C: HashMapContext<K>,
    {
        let cap = map.capacity() as usize;
        let mask = cap - 1;
        let mut used = 0usize;
        for idx in 0..cap {
            let metadata = unsafe { *map.metadata.add(idx) };
            if !metadata.is_used() {
                continue;
            }
            used += 1;

            let mut probe =
                (map.context.hash(unsafe { &*map.keys.add(idx) }) & mask as u64) as usize;
            while probe != idx {
                assert!(unsafe { (*map.metadata.add(probe)).is_used() });
                probe = (probe + 1) & mask;
            }
        }
        assert_eq!(map.count() as usize, used);
    }

    #[test]
    fn basic_usage() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;

        let layout = Map::layout_for_capacity(16);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        let count = 5u32;
        let mut total = 0;
        for i in 0..count {
            map.put(i, i).unwrap();
            total += i;
        }

        assert_eq!(u64::from(total), sum_keys(&mut map));

        let mut sum = 0;
        for i in 0..count {
            assert_eq!(Some(i), map.get(&i));
            sum += map.get(&i).unwrap();
        }
        assert_eq!(total, sum);
    }

    #[test]
    fn ensure_total_capacity() {
        type Map = AutoHashMapUnmanaged<i32, i32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        let initial_capacity = map.capacity();
        assert!(initial_capacity >= 20);
        for i in 0..20 {
            assert!(map.fetch_put_assume_capacity(i, i + 10).is_none());
        }
        // Shouldn't resize from putAssumeCapacity.
        assert_eq!(initial_capacity, map.capacity());
    }

    #[test]
    fn ensure_unused_capacity_with_removals() {
        type Map = AutoHashMapUnmanaged<i32, i32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..100 {
            map.ensure_unused_capacity(1).unwrap();
            map.put_assume_capacity_no_clobber(i, i);
            assert!(map.remove(&i));
        }
    }

    #[test]
    fn clear_retaining_capacity() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 16;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        map.clear_retaining_capacity();

        map.put(1, 1).unwrap();
        assert_eq!(Some(1), map.get(&1));
        assert_eq!(1, map.count());

        map.clear_retaining_capacity();
        map.put_assume_capacity_no_clobber(1, 1);
        assert_eq!(Some(1), map.get(&1));
        assert_eq!(1, map.count());

        let actual_cap = map.capacity();
        assert!(actual_cap > 0);

        map.clear_retaining_capacity();
        map.clear_retaining_capacity();
        assert_eq!(0, map.count());
        assert_eq!(actual_cap, map.capacity());
        assert!(!map.contains(&1));
    }

    #[test]
    fn ensure_total_capacity_with_existing_elements() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 8;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        map.put(0, 0).unwrap();
        assert_eq!(1, map.count());
        assert_eq!(cap, map.capacity());

        assert_eq!(Err(MapError::OutOfMemory), map.ensure_total_capacity(65));
        assert_eq!(1, map.count());
        assert_eq!(cap, map.capacity());
    }

    #[test]
    fn remove() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..16 {
            map.put(i, i).unwrap();
        }

        for i in 0..16 {
            if i % 3 == 0 {
                assert!(map.remove(&i));
            }
        }
        assert_eq!(10, map.count());

        for kv in map.iterator() {
            unsafe {
                assert_eq!(*kv.key_ptr, *kv.value_ptr);
                assert_ne!(*kv.key_ptr % 3, 0);
            }
        }

        for i in 0..16 {
            if i % 3 == 0 {
                assert!(!map.contains(&i));
            } else {
                assert_eq!(Some(i), map.get(&i));
            }
        }
    }

    #[test]
    fn reverse_removes() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..16 {
            map.put_no_clobber(i, i).unwrap();
        }

        for i in (1..=16u32).rev() {
            assert!(map.remove(&(i - 1)));
            assert!(!map.contains(&(i - 1)));
            for j in 0..i - 1 {
                assert_eq!(Some(j), map.get(&j));
            }
        }

        assert_eq!(0, map.count());
    }

    #[test]
    fn multiple_removes_on_same_metadata() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..16 {
            map.put(i, i).unwrap();
        }

        map.remove(&7);
        map.remove(&15);
        map.remove(&14);
        map.remove(&13);
        assert!(!map.contains(&7));
        assert!(!map.contains(&15));
        assert!(!map.contains(&14));
        assert!(!map.contains(&13));

        for i in 0..13 {
            if i == 7 {
                assert!(!map.contains(&i));
            } else {
                assert_eq!(Some(i), map.get(&i));
            }
        }

        map.put(15, 15).unwrap();
        map.put(13, 13).unwrap();
        map.put(14, 14).unwrap();
        map.put(7, 7).unwrap();
        for i in 0..16 {
            assert_eq!(Some(i), map.get(&i));
        }
    }

    #[test]
    fn put_and_remove_loop_in_random_order() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        let size = 32usize;
        let iterations = 100usize;

        let mut keys: Vec<u32> = (0..size as u32).collect();
        let mut state: u64 = 0;

        for _ in size..iterations {
            // Fisher-Yates shuffle with a deterministic generator.
            for j in (1..keys.len()).rev() {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let k = ((state >> 33) as usize) % (j + 1);
                keys.swap(j, k);
            }

            for &key in &keys {
                map.put(key, key).unwrap();
            }
            assert_eq!(size as u32, map.count());

            for &key in &keys {
                assert!(map.remove(&key));
            }
            assert_eq!(0, map.count());
        }
    }

    #[test]
    fn put() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..16 {
            map.put(i, i).unwrap();
        }

        for i in 0..16 {
            assert_eq!(Some(i), map.get(&i));
        }

        for i in 0..16 {
            map.put(i, i * 16 + 1).unwrap();
        }

        for i in 0..16 {
            assert_eq!(Some(i * 16 + 1), map.get(&i));
        }
    }

    #[test]
    fn put_full_load() {
        type Map = AutoHashMapUnmanaged<usize, usize, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 16usize;

        let layout = Map::layout_for_capacity(cap as u32);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..cap {
            map.put(i, i).unwrap();
        }
        for i in 0..cap {
            assert_eq!(Some(i), map.get(&i));
        }

        assert_eq!(Err(MapError::OutOfMemory), map.put(cap, cap));
    }

    #[test]
    fn put_assume_capacity() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..20 {
            map.put_assume_capacity_no_clobber(i, i);
        }

        let mut sum = 0;
        for i in 0..20 {
            sum += unsafe { *map.get_ptr(&i).unwrap() };
        }
        assert_eq!(190, sum);

        for i in 0..20 {
            map.put_assume_capacity(i, 1);
        }

        let mut sum = 0;
        for i in 0..20 {
            sum += map.get(&i).unwrap();
        }
        assert_eq!(20, sum);
    }

    #[test]
    fn repeat_put_assume_capacity_remove() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32u32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        let limit = cap;

        for i in 0..limit {
            map.put_assume_capacity_no_clobber(i, i);
        }

        // Repeatedly delete/insert an entry without resizing the map. Put to
        // different keys so entries don't land in the just-freed slot.
        for i in 0..10 * limit {
            assert!(map.remove(&i));
            if i % 2 == 0 {
                map.put_assume_capacity_no_clobber(limit + i, i);
            } else {
                map.put_assume_capacity(limit + i, i);
            }
        }

        for i in 9 * limit..10 * limit {
            assert_eq!(Some(i), map.get(&(limit + i)));
        }
        assert_eq!(limit, map.count());
    }

    #[derive(Debug, Clone, Copy, Default)]
    struct IdentityContext;

    impl HashMapContext<u32> for IdentityContext {
        fn hash(&self, key: &u32) -> u64 {
            u64::from(*key)
        }

        fn eql(&self, a: &u32, b: &u32) -> bool {
            a == b
        }
    }

    #[test]
    fn no_clobber_move_after_remove_at_max_load() {
        type Map = HashMapUnmanaged<u32, u32, IdentityContext, 80>;
        let cap = 16u32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, IdentityContext);

        // Fill the map to its maximum load.
        let max_load = map.max_load();
        for i in 0..max_load {
            map.put_assume_capacity_no_clobber(i, i);
        }

        // Model a managed-cell move: remove the source and insert the value
        // at a destination known to be absent. This must work at maximum load
        // for any number of moves since removal genuinely frees a slot.
        for i in 0..100u32 {
            let src = i;
            let dst = i + max_load;
            assert!(map.remove(&src));
            map.put_assume_capacity_no_clobber(dst, dst);

            assert_eq!(max_load, map.count());
            assert_eq!(Some(dst), map.get(&dst));
            expect_canonical(&map);
        }
    }

    #[derive(Debug, Clone, Copy, Default)]
    struct ConstantHashContext;

    impl HashMapContext<u32> for ConstantHashContext {
        fn hash(&self, _key: &u32) -> u64 {
            14
        }

        fn eql(&self, a: &u32, b: &u32) -> bool {
            a == b
        }
    }

    #[test]
    fn removal_keeps_colliding_clusters_findable() {
        // All keys hash to the same home slot near the end of the table so
        // that clusters wrap around the index mask. This exercises the cyclic
        // arithmetic in backward-shift deletion.
        type Map = HashMapUnmanaged<u32, u32, ConstantHashContext, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 16u32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, ConstantHashContext);

        // Fill half the table: the cluster spans the wraparound point.
        for i in 0..cap / 2 {
            map.put_assume_capacity_no_clobber(i, i);
        }

        // Remove from the middle of the cluster and verify all remaining
        // entries stay findable after every removal.
        let mut removed = 0u32;
        for key in [3u32, 0, 7, 4, 1, 6, 2, 5] {
            assert!(map.remove(&key));
            removed += 1;

            for i in 0..cap / 2 {
                let v = map.get(&i);
                if map.contains(&i) {
                    assert_eq!(Some(i), v);
                }
            }
            assert_eq!(cap / 2 - removed, map.count());
            expect_canonical(&map);
        }
    }

    #[test]
    fn removal_from_a_completely_full_table() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64u32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        // A 100% load factor allows filling every raw slot, so removal cannot
        // rely on a free slot to terminate its cluster scan.
        for i in 0..cap {
            map.put_assume_capacity_no_clobber(i, i);
        }
        assert_eq!(cap, map.count());

        // Remove every other key, verifying everything else stays findable.
        let mut expected = cap;
        for i in 0..cap {
            if i % 2 != 0 {
                continue;
            }
            assert!(map.remove(&i));
            expected -= 1;
            assert_eq!(expected, map.count());
        }

        for i in 0..cap {
            if i % 2 == 0 {
                assert_eq!(None, map.get(&i));
            } else {
                assert_eq!(Some(i), map.get(&i));
            }
        }
        expect_canonical(&map);
    }

    /// Small deterministic generator for the random-operation test.
    struct Lcg(u64);

    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // splitmix64 finalizer for better bit distribution
            let mut x = self.0;
            x ^= x >> 30;
            x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^= x >> 31;
            x
        }

        fn below(&mut self, limit: u32) -> u32 {
            (self.next_u64() % u64::from(limit)) as u32
        }
    }

    #[test]
    fn random_operations_against_an_oracle() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64u32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        let mut oracle: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        let mut rng = Lcg(0xdead_beef);

        // A small key space forces frequent hits, misses, and re-insertions
        // at every load factor from empty to completely full.
        let key_space = cap + cap / 2;
        for _ in 0..20_000 {
            let key = rng.below(key_space);
            match rng.below(4) {
                0 | 1 => {
                    let value = rng.next_u64() as u32;
                    match map.put(key, value) {
                        Ok(()) => {
                            oracle.insert(key, value);
                        }
                        Err(_) => {
                            // Map is full: the oracle must not know this key
                            // (put on an existing key always succeeds).
                            assert!(!oracle.contains_key(&key));
                            assert_eq!(map.count(), map.capacity());
                        }
                    }
                }
                2 => {
                    assert_eq!(oracle.remove(&key).is_some(), map.remove(&key));
                }
                3 => {
                    assert_eq!(oracle.get(&key).copied(), map.get(&key));
                }
                _ => unreachable!(),
            }

            assert_eq!(oracle.len() as u32, map.count());
        }

        // Final full comparison plus the canonical placement invariant.
        for (key, value) in &oracle {
            assert_eq!(Some(*value), map.get(key));
        }
        expect_canonical(&map);
    }

    #[test]
    fn get_or_put() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..10 {
            map.put(i * 2, 2).unwrap();
        }

        for i in 0..20 {
            map.get_or_put_value(i, 1).unwrap();
        }

        let mut sum = 0;
        for i in 0..20 {
            sum += map.get(&i).unwrap();
        }

        assert_eq!(30, sum);
    }

    #[test]
    fn basic_hash_map_usage() {
        type Map = AutoHashMapUnmanaged<i32, i32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 32;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        assert_eq!(None, map.fetch_put(1, 11).unwrap());
        assert_eq!(None, map.fetch_put(2, 22).unwrap());
        assert_eq!(None, map.fetch_put(3, 33).unwrap());
        assert_eq!(None, map.fetch_put(4, 44).unwrap());

        map.put_no_clobber(5, 55).unwrap();
        assert_eq!(55, map.fetch_put(5, 66).unwrap().unwrap().value);
        assert_eq!(66, map.fetch_put(5, 55).unwrap().unwrap().value);

        let gop1 = map.get_or_put(5).unwrap();
        assert!(gop1.found_existing);
        assert_eq!(55, unsafe { *gop1.value_ptr });
        unsafe { *gop1.value_ptr = 77 };
        assert_eq!(77, unsafe { *map.get_entry(&5).unwrap().value_ptr });

        let gop2 = map.get_or_put(99).unwrap();
        assert!(!gop2.found_existing);
        unsafe { *gop2.value_ptr = 42 };
        assert_eq!(42, unsafe { *map.get_entry(&99).unwrap().value_ptr });

        let gop3 = map.get_or_put_value(5, 5).unwrap();
        assert_eq!(77, unsafe { *gop3.value_ptr });

        let gop4 = map.get_or_put_value(100, 41).unwrap();
        assert_eq!(41, unsafe { *gop4.value_ptr });

        assert!(map.contains(&2));
        assert_eq!(22, unsafe { *map.get_entry(&2).unwrap().value_ptr });
        assert_eq!(Some(22), map.get(&2));

        let rmv1 = map.fetch_remove(&2).unwrap();
        assert_eq!(2, rmv1.key);
        assert_eq!(22, rmv1.value);
        assert!(map.fetch_remove(&2).is_none());
        assert!(!map.remove(&2));
        assert!(map.get_entry(&2).is_none());
        assert_eq!(None, map.get(&2));

        assert!(map.remove(&3));
    }

    #[test]
    fn ensure_unused_capacity() {
        type Map = AutoHashMapUnmanaged<u64, u64, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        map.ensure_unused_capacity(32).unwrap();
        assert_eq!(
            Err(MapError::OutOfMemory),
            map.ensure_unused_capacity(cap + 1)
        );
    }

    #[test]
    fn remove_by_ptr() {
        type Map = AutoHashMapUnmanaged<i32, u64, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        for i in 0..10 {
            map.put(i, 0).unwrap();
        }

        assert_eq!(10, map.count());

        for i in 0..10 {
            let key_ptr = map.get_key_ptr(&i);
            assert!(key_ptr.is_some());

            if let Some(ptr) = key_ptr {
                map.remove_by_ptr(ptr);
            }
        }

        assert_eq!(0, map.count());
    }

    #[test]
    fn remove_by_ptr_zero_sized_key() {
        type Map = AutoHashMapUnmanaged<i32, u64, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        map.put(0, 0).unwrap();

        assert_eq!(1, map.count());

        let key_ptr = map.get_key_ptr(&0);
        assert!(key_ptr.is_some());

        if let Some(ptr) = key_ptr {
            map.remove_by_ptr(ptr);
        }

        assert_eq!(0, map.count());
    }

    #[test]
    fn repeat_fetch_remove() {
        type Map = AutoHashMapUnmanaged<u64, (), DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 64;

        let layout = Map::layout_for_capacity(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let mut map = Map::init(OffsetBuf::init(base), layout, AutoContext);

        map.put_assume_capacity(0, ());
        map.put_assume_capacity(1, ());
        map.put_assume_capacity(2, ());
        map.put_assume_capacity(3, ());

        // fetchRemove() should make slots available.
        for _ in 0..10 {
            assert!(map.fetch_remove(&3).is_some());
            map.put_assume_capacity(3, ());
        }

        assert!(map.get(&0).is_some());
        assert!(map.get(&1).is_some());
        assert!(map.get(&2).is_some());
        assert!(map.get(&3).is_some());
    }

    #[test]
    fn offset_hash_map_basic_usage() {
        type OffsetMap = AutoOffsetHashMap<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 16;

        let layout = OffsetMap::layout(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let offset_map = OffsetMap::init(OffsetBuf::init(base), layout);
        let mut map = unsafe { offset_map.map(base, AutoContext) };

        let count = 5u32;
        let mut total = 0;
        for i in 0..count {
            map.put(i, i).unwrap();
            total += i;
        }

        assert_eq!(u64::from(total), sum_keys(&mut map));

        let mut sum = 0;
        for i in 0..count {
            assert_eq!(Some(i), map.get(&i));
            sum += map.get(&i).unwrap();
        }
        assert_eq!(total, sum);
    }

    #[test]
    fn offset_hash_map_remake_map() {
        type OffsetMap = AutoOffsetHashMap<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let cap = 16;

        let layout = OffsetMap::layout(cap);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();
        let offset_map = OffsetMap::init(OffsetBuf::init(base), layout);

        {
            let mut map = unsafe { offset_map.map(base, AutoContext) };
            map.put(5, 5).unwrap();
        }

        {
            let map = unsafe { offset_map.map(base, AutoContext) };
            assert_eq!(Some(5), map.get(&5));
        }
    }

    #[test]
    fn offset_hash_map_maximum_load_leaves_probe_headroom() {
        type OffsetMap = AutoOffsetHashMap<u32, u32, 80>;
        let requested_size = 16;

        let layout = OffsetMap::layout(requested_size);
        let mut buf = test_buffer(layout);
        let base = buf.as_mut_ptr().cast::<u8>();

        let offset_map = OffsetMap::init(OffsetBuf::init(base), layout);
        let mut map = unsafe { offset_map.map(base, AutoContext) };

        assert!(map.capacity() > requested_size);
        assert!(map.max_load() >= requested_size);
        assert!(map.max_load() < map.capacity());

        for i in 0..requested_size {
            map.put(i, i).unwrap();
        }
        for _ in 0..100 {
            for i in 0..requested_size {
                assert!(map.remove(&i));
                map.put(i, i).unwrap();
            }
        }

        for i in 0..requested_size {
            assert_eq!(Some(i), map.get(&i));
        }
    }

    #[test]
    fn layout_for_capacity_no_overflow_for_large_capacity() {
        // Prior to the upstream fix, the capacity was multiplied before being
        // widened to usize, causing overflow when `cap * size_of(K)` exceeded
        // 2^32.
        type Map = AutoHashMapUnmanaged<u64, u64, DEFAULT_MAX_LOAD_PERCENTAGE>;

        // 2^30 * 8 = 2^33, which wraps to zero in a 32-bit multiplication.
        let large_cap: u32 = 1 << 30;
        let layout = Map::layout_for_capacity(large_cap);

        let min_expected: usize = large_cap as usize * (size_of::<u64>() + size_of::<u64>());
        assert!(layout.total_size >= min_expected);

        // Also verify the individual offsets don't wrap.
        assert!(layout.keys_start > 0);
        assert!(layout.vals_start > layout.keys_start);
    }

    #[test]
    fn metadata_representation() {
        // The metadata byte packs a 7-bit fingerprint and the used flag.
        assert_eq!(size_of::<Metadata>(), 1);
        assert_eq!(align_of::<Metadata>(), 1);
        assert!(Metadata::FREE.is_free());

        let mut m = Metadata::FREE;
        m.fill(0);
        assert!(m.is_used());
        assert!(!m.is_free());
        assert_eq!(0, m.fingerprint());

        let mut m = Metadata::FREE;
        m.fill(Metadata::take_fingerprint(u64::MAX));
        assert_eq!(0x7f, m.fingerprint());
        assert_eq!(0xff, m.0);
    }

    #[test]
    fn header_sits_before_metadata() {
        type Map = AutoHashMapUnmanaged<u32, u32, DEFAULT_MAX_LOAD_PERCENTAGE>;
        let layout = Map::layout_for_capacity(16);
        assert_eq!(layout.metadata_start, size_of::<Header>());
        assert_eq!(size_of::<Header>(), 4);
    }
}
