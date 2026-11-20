//! Kitty graphics image and placement storage for a single terminal screen.
//!
//! This is a port of `src/terminal/kitty/graphics_storage.zig`. It owns every
//! transmitted image, the chunked load in progress, and the placements that
//! position images on the screen. It also implements eviction, deletion,
//! relative-placement chains, scroll adjustment, and animation playback.
//!
//! # Divergences from Ghostty
//!
//! - Ghostty's storage takes `*Screen` (and `*Terminal` for scroll/delete
//!   geometry). `Terminal` is not ported, so methods take a [`PageList`] plus
//!   the explicit data they need: a [`CellMetrics`] value replacing the
//!   terminal's `cols`, `rows`, `width_px`, and `height_px`, a [`ScrollRegion`]
//!   for margin-limited scrolls, and a cursor [`Point`] for cursor deletes.
//!   A future `Screen` wrapper can call these directly.
//! - Tracked placement pins are [`PinId`]s instead of raw `*Pin` pointers.
//!   [`ScrollMargins`] records the pins to restore and applies them through
//!   [`PageList::pin_mut`] in [`ScrollMargins::end`], which therefore takes the
//!   page list again.
//! - Generation stamps are `u64` values from a process-global [`AtomicU64`],
//!   matching the observable monotonic counter rather than platform-specific
//!   fallback implementations.
//! - Maps are [`HashMap`]s. Every choice that depended on map iteration order
//!   upstream is made deterministic here: eviction candidates are selected by
//!   priority, transmission, then id, and preferred placements by
//!   [`PlacementId::preferred_over`].
//! - [`PendingImage`] completion takes a `Vec<u8>` and returns the pixels back
//!   in the error position when the ticket is stale, preserving upstream's
//!   "the caller still owns the data" contract.
//! - Image accessors return borrowed [`Image`] values; Rust callers cannot use
//!   upstream's pointer-to-value copies. `image_ptr_by_id_or_number` is the
//!   mutable variant for the animation command handlers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use super::graphics_command::{AnimationFrames, DeleteAction, Format};
use super::graphics_image::{Data, Image, Limits, Rect};
use super::graphics_pixel::rgba_from_format;
use crate::terminal::pagelist::{PageList, Pin, PinId, PinOverflow};
use crate::terminal::point::{Coordinate, Point, Tag};
use crate::terminal::size::CellCountInt;

/// Process-global generation counter.
///
/// Stamps are unique and strictly monotonic process-wide, starting at 1; zero
/// means "never stamped". A global counter (rather than a per-storage one)
/// lets consumers use a stamp alone as a cache key with no ambiguity across
/// screens, storage resets, or separate terminals.
static GENERATION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the next unique, monotonically increasing generation stamp.
pub fn next_generation() -> u64 {
    GENERATION_COUNTER.fetch_add(1, Ordering::Relaxed) + 1
}

/// The subset of terminal geometry that placement math needs.
///
/// Replaces the `*Terminal` argument used by upstream for `cols`, `rows`,
/// `width_px`, and `height_px`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMetrics {
    /// Active-area column count.
    pub cols: CellCountInt,
    /// Active-area row count.
    pub rows: CellCountInt,
    /// Terminal width in pixels.
    pub width_px: u32,
    /// Terminal height in pixels.
    pub height_px: u32,
}

impl CellMetrics {
    /// Construct metrics from the four terminal values.
    pub const fn new(
        cols: CellCountInt,
        rows: CellCountInt,
        width_px: u32,
        height_px: u32,
    ) -> Self {
        Self {
            cols,
            rows,
            width_px,
            height_px,
        }
    }
}

/// The scrolling region, in zero-based screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollRegion {
    /// Top margin row (inclusive).
    pub top: i64,
    /// Bottom margin row (inclusive).
    pub bottom: i64,
    /// Left margin column (inclusive).
    pub left: i64,
    /// Right margin column (inclusive).
    pub right: i64,
}

impl ScrollRegion {
    /// A region covering the entire screen.
    pub const fn full(rows: CellCountInt, cols: CellCountInt) -> Self {
        Self {
            top: 0,
            bottom: rows as i64 - 1,
            left: 0,
            right: cols as i64 - 1,
        }
    }
}

/// How the row operation behind a begin/end pair moves tracked pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollOp {
    /// The operation shifts the entire active window down (it creates
    /// scrollback), so every placement anchored in the active area changes
    /// active position and must be restored.
    WindowShift,

    /// The operation moves rows in place within the scrolling region: pins
    /// outside the region keep their active position without help.
    InPlace,
}

/// The storage error surface. Upstream only fails with `OutOfMemory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    /// An allocation or byte reservation could not be satisfied.
    OutOfMemory,
}

/// A storage result.
pub type StorageResult<T> = std::result::Result<T, StorageError>;

/// How [`ImageStorage::next_image_id`] selects its starting point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageIdMode {
    /// Start at 1, matching Kitty's `get_free_client_id`.
    Explicit,
    /// Start at the rolling implicit counter.
    Implicit,
}

/// Internal placement IDs are assigned for placements created without an
/// explicit ID; external IDs are client-specified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlacementIdTag {
    /// Assigned by the storage.
    Internal,
    /// Supplied by the client.
    External,
}

/// A placement's ID within its namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlacementId {
    /// Which namespace the ID belongs to.
    pub tag: PlacementIdTag,
    /// The raw ID.
    pub id: u32,
}

impl PlacementId {
    /// An internal placement ID.
    pub const fn internal(id: u32) -> Self {
        Self {
            tag: PlacementIdTag::Internal,
            id,
        }
    }

    /// An external placement ID.
    pub const fn external(id: u32) -> Self {
        Self {
            tag: PlacementIdTag::External,
            id,
        }
    }

    /// Deterministic preference order for operations that must pick one
    /// placement out of several: external IDs win over internal ones, and
    /// lower IDs win within a tag.
    pub fn preferred_over(self, other: Self) -> bool {
        match (self.tag, other.tag) {
            (PlacementIdTag::External, PlacementIdTag::Internal) => true,
            (PlacementIdTag::Internal, PlacementIdTag::External) => false,
            _ => self.id < other.id,
        }
    }
}

/// The unique key of a placement: image ID plus placement ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlacementKey {
    /// The image the placement belongs to.
    pub image_id: u32,
    /// The placement's ID.
    pub placement_id: PlacementId,
}

impl PlacementKey {
    /// True if both keys are identical.
    pub fn eql(self, other: Self) -> bool {
        self == other
    }
}

/// A parent reference for a relative placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Relative {
    /// The parent placement. Resolved to a concrete key at creation time.
    pub parent: PlacementKey,

    /// Cell offsets from the parent's origin (`H=`/`V=`).
    pub horizontal_offset: i32,
    /// Cell offsets from the parent's origin (`H=`/`V=`).
    pub vertical_offset: i32,
}

impl Relative {
    /// A relative reference with no offset.
    pub const fn new(parent: PlacementKey) -> Self {
        Self {
            parent,
            horizontal_offset: 0,
            vertical_offset: 0,
        }
    }
}

/// Where a placement is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// Exactly placed on a tracked screen pin.
    Pin(PinId),

    /// Virtual placement (`U=1`) for unicode placeholders.
    Virtual,

    /// Placed relative to a parent placement (`P=`/`Q=`).
    Relative(Relative),
}

impl Location {
    /// The tracked pin ID for a pin-backed location.
    ///
    /// # Panics
    ///
    /// Panics if the location is virtual or relative.
    pub fn unwrap_pin(self) -> PinId {
        match self {
            Self::Pin(id) => id,
            Self::Virtual | Self::Relative(_) => {
                panic!("location is not pin-backed")
            }
        }
    }
}

/// The rectangle a placement's source request selects from an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRect {
    /// Source X origin.
    pub x: u32,
    /// Source Y origin.
    pub y: u32,
    /// Source width.
    pub width: u32,
    /// Source height.
    pub height: u32,
}

/// The size of a placement in grid cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridSize {
    /// Occupied columns.
    pub cols: u32,
    /// Occupied rows.
    pub rows: u32,
}

/// A placement positions an image on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The location where this placement should be drawn.
    pub location: Location,

    /// Offset in pixels from the top-left of the cell.
    pub x_offset: u32,
    /// Offset in pixels from the top-left of the cell.
    pub y_offset: u32,

    /// Source rectangle for the image to pull from.
    pub source_x: u32,
    /// Source rectangle for the image to pull from.
    pub source_y: u32,
    /// Source rectangle for the image to pull from.
    pub source_width: u32,
    /// Source rectangle for the image to pull from.
    pub source_height: u32,

    /// The columns this image occupies.
    pub columns: u32,
    /// The rows this image occupies.
    pub rows: u32,

    /// The z-index for this placement.
    pub z: i32,
}

impl Default for Placement {
    /// A virtual placement with zeroed geometry.
    ///
    /// Upstream `Placement` has no default; this exists so construction can use
    /// `..Placement::default()` in tests and call sites.
    fn default() -> Self {
        Self {
            location: Location::Virtual,
            x_offset: 0,
            y_offset: 0,
            source_x: 0,
            source_y: 0,
            source_width: 0,
            source_height: 0,
            columns: 0,
            rows: 0,
            z: 0,
        }
    }
}

impl Placement {
    /// A virtual placement with zeroed geometry at the given location.
    pub fn new(location: Location) -> Self {
        Self {
            location,
            ..Self::default()
        }
    }

    /// Release any tracked pin used by this placement.
    pub fn deinit(&self, pages: &mut PageList) {
        if let Location::Pin(id) = self.location {
            pages.untrack_pin(id);
        }
    }

    /// The tracked pin value for a pin-backed placement.
    pub fn pin(&self, pages: &PageList) -> Option<Pin> {
        match self.location {
            Location::Pin(id) => Some(pages.pin_get(id)),
            Location::Virtual | Location::Relative(_) => None,
        }
    }

    /// Multiply two protocol-controlled values without wrapping.
    fn saturating_mul(lhs: u32, rhs: u32) -> u32 {
        lhs.saturating_mul(rhs)
    }

    /// Scale a dimension by an aspect ratio and round to the nearest integer.
    fn scale_dimension(value: u32, numerator: u32, denominator: u32) -> u32 {
        if denominator == 0 {
            return 0;
        }

        let rounded = (u64::from(value) * u64::from(numerator) + u64::from(denominator) / 2)
            / u64::from(denominator);
        u32::try_from(rounded).unwrap_or(u32::MAX)
    }

    /// The requested source rectangle intersected with the image.
    ///
    /// A zero width or height requests the full corresponding image dimension
    /// before intersection, as defined by the Kitty protocol.
    pub fn source_rect(&self, image: &Image) -> SourceRect {
        let x = self.source_x.min(image.width);
        let y = self.source_y.min(image.height);
        SourceRect {
            x,
            y,
            width: if self.source_width > 0 {
                self.source_width
            } else {
                image.width
            }
            .min(image.width - x),
            height: if self.source_height > 0 {
                self.source_height
            } else {
                image.height
            }
            .min(image.height - y),
        }
    }

    /// The placement offset clamped within the first cell.
    ///
    /// Pixel geometry may temporarily be unavailable, in which case there is no
    /// valid offset within the cell.
    pub fn cell_offset(&self, metrics: &CellMetrics) -> (u32, u32) {
        if metrics.cols == 0 || metrics.rows == 0 {
            return (0, 0);
        }
        let cell_width = metrics.width_px / u32::from(metrics.cols);
        let cell_height = metrics.height_px / u32::from(metrics.rows);

        (
            if cell_width > 0 {
                self.x_offset.min(cell_width - 1)
            } else {
                0
            },
            if cell_height > 0 {
                self.y_offset.min(cell_height - 1)
            } else {
                0
            },
        )
    }

    /// The size of this placement's image in pixels, taking the source
    /// rectangle, specified rows/columns, and aspect ratio into account.
    pub fn pixel_size(&self, image: &Image, metrics: &CellMetrics) -> (u32, u32) {
        let source = self.source_rect(image);
        let width = source.width;
        let height = source.height;

        // Without explicit columns or rows the placement is the native size.
        if self.columns == 0 && self.rows == 0 {
            return (width, height);
        }

        let cell_width = if metrics.cols > 0 {
            metrics.width_px / u32::from(metrics.cols)
        } else {
            0
        };
        let cell_height = if metrics.rows > 0 {
            metrics.height_px / u32::from(metrics.rows)
        } else {
            0
        };
        let cell_offset = self.cell_offset(metrics);

        // Both specified: the destination is fixed and has no aspect-ratio
        // correction.
        if self.columns > 0 && self.rows > 0 {
            let calc_width = Self::saturating_mul(cell_width, self.columns);
            let calc_height = Self::saturating_mul(cell_height, self.rows);
            return (
                calc_width.saturating_sub(cell_offset.0),
                calc_height.saturating_sub(cell_offset.1),
            );
        }

        // Only columns specified: derive the height from the aspect ratio.
        if self.columns > 0 {
            let calc_width =
                Self::saturating_mul(cell_width, self.columns).saturating_sub(cell_offset.0);
            let calc_height = Self::scale_dimension(calc_width, height, width);
            return (calc_width, calc_height);
        }

        // Only rows specified: derive the width from the aspect ratio.
        let calc_height =
            Self::saturating_mul(cell_height, self.rows).saturating_sub(cell_offset.1);
        let calc_width = Self::scale_dimension(calc_height, width, height);
        (calc_width, calc_height)
    }

    /// The size in grid cells that this placement takes up.
    pub fn grid_size(&self, image: &Image, metrics: &CellMetrics) -> GridSize {
        if self.columns > 0 && self.rows > 0 {
            return GridSize {
                cols: self.columns,
                rows: self.rows,
            };
        }

        let (width, height) = self.pixel_size(image, metrics);
        let (offset_x, offset_y) = self.cell_offset(metrics);
        let cell_width = if metrics.cols > 0 {
            metrics.width_px / u32::from(metrics.cols)
        } else {
            0
        };
        let cell_height = if metrics.rows > 0 {
            metrics.height_px / u32::from(metrics.rows)
        } else {
            0
        };

        // A zero cell size can only happen while pixel geometry is unavailable;
        // upstream's `divCeil` returns 0 in that case.
        GridSize {
            cols: if cell_width == 0 {
                0
            } else {
                width.saturating_add(offset_x).div_ceil(cell_width)
            },
            rows: if cell_height == 0 {
                0
            } else {
                height.saturating_add(offset_y).div_ceil(cell_height)
            },
        }
    }

    /// Permanently clip `count` rows off the top, which currently spans `span`
    /// grid rows, by shrinking the source rectangle.
    ///
    /// Requires `0 < count < span`. Returns false if no visible source pixels
    /// would remain, in which case the placement is unmodified and should be
    /// deleted.
    fn clip_top(&mut self, image: &Image, metrics: &CellMetrics, count: u32, span: u32) -> bool {
        assert!(count > 0 && count < span);
        let src = self.source_rect(image);
        let crop = if self.rows > 0 {
            // Scaled placement: each grid row shows an equal fraction.
            (u64::from(src.height) * u64::from(count) / u64::from(span)) as u32
        } else {
            // Native size: each grid row shows one cell height of source pixels.
            let cell_height = if metrics.rows > 0 {
                metrics.height_px / u32::from(metrics.rows)
            } else {
                0
            };
            Self::saturating_mul(cell_height, count)
        };
        if crop >= src.height {
            return false;
        }
        self.source_x = src.x;
        self.source_y = src.y + crop;
        self.source_width = src.width;
        self.source_height = src.height - crop;
        if self.rows > 0 {
            self.rows -= count;
        }
        true
    }

    /// [`Placement::clip_top`], but clipping `count` rows off the bottom.
    fn clip_bottom(&mut self, image: &Image, metrics: &CellMetrics, count: u32, span: u32) -> bool {
        assert!(count > 0 && count < span);
        let src = self.source_rect(image);

        // An empty source can never be clipped smaller. This also guarantees we
        // never store an explicit zero source height, which would be
        // reinterpreted as "full image".
        if src.height == 0 {
            return false;
        }

        if self.rows > 0 {
            let crop = (u64::from(src.height) * u64::from(count) / u64::from(span)) as u32;
            if crop >= src.height {
                return false;
            }
            self.source_height = src.height - crop;
            self.rows -= count;
        } else {
            let cell_height = if metrics.rows > 0 {
                metrics.height_px / u32::from(metrics.rows)
            } else {
                0
            };
            let visible = Self::saturating_mul(cell_height, span - count);
            let offset = self.cell_offset(metrics).1;
            if visible <= offset {
                return false;
            }
            self.source_height = src.height.min(visible - offset);
        }
        self.source_x = src.x;
        self.source_y = src.y;
        self.source_width = src.width;
        true
    }

    /// The rectangle this placement occupies on the screen.
    ///
    /// Returns `None` for virtual and relative placements (they have no screen
    /// position of their own), for garbage pins, and when unavailable pixel
    /// geometry makes the grid empty.
    pub fn rect(&self, image: &Image, pages: &PageList, metrics: &CellMetrics) -> Option<Rect> {
        let grid = self.grid_size(image, metrics);
        let pin = match self.location {
            Location::Pin(id) => pages.pin_get(id),
            Location::Virtual | Location::Relative(_) => return None,
        };
        if pin.garbage {
            return None;
        }
        if grid.cols == 0 || grid.rows == 0 || metrics.cols == 0 {
            return None;
        }

        let mut br = match pages.pin_down_overflow(pin, grid.rows as usize - 1) {
            PinOverflow::Offset(pin) => pin,
            PinOverflow::Overflow { end, .. } => end,
        };
        br.x = u32::min(
            // Subtract one because `x` already counts as one column wide.
            u32::from(pin.x).saturating_add(grid.cols - 1),
            u32::from(metrics.cols) - 1,
        ) as CellCountInt;

        Some(Rect {
            top_left: pin,
            bottom_right: br,
        })
    }
}

/// A ticket for attaching pixels to an image that was added before its pixels
/// arrived.
///
/// The ticket only works for the exact image it was issued for. If the image
/// was deleted, evicted, or replaced by a new transmission with the same ID in
/// the meantime, completing it does nothing and returns the pixels to the
/// caller in the error position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingImage {
    /// The ID of the pending image.
    pub id: u32,

    /// The image's `transmission`, which tells it apart from any later image
    /// with the same ID.
    pub transmission: u64,
}

impl PendingImage {
    /// The image this ticket was issued for, or `None` if it is no longer in
    /// storage.
    fn image<'a>(&self, storage: &'a ImageStorage) -> Option<&'a Image> {
        let img = storage.images.get(&self.id)?;
        (img.transmission == self.transmission).then_some(img)
    }

    /// Attach the image's decoded pixels.
    ///
    /// Returns `Ok(())` and takes ownership of `data` only if the image is
    /// still the one this ticket was issued for, its pixels are still pending,
    /// and `data` has exactly the expected length. Otherwise the pixels are
    /// returned in `Err` and nothing changes.
    ///
    /// Completing an image keeps its `generation`.
    pub fn complete(
        &self,
        storage: &mut ImageStorage,
        data: Vec<u8>,
    ) -> std::result::Result<(), Vec<u8>> {
        let Some(img) = self.image(storage) else {
            return Err(data);
        };
        let expected_len = match img.data {
            Data::Complete(_) => return Err(data),
            Data::Pending(len) => len,
        };
        if data.len() != expected_len {
            return Err(data);
        }

        let img = storage
            .images
            .get_mut(&self.id)
            .expect("pending image disappeared");
        img.data = Data::Complete(data);
        storage.mark_mutated();
        Ok(())
    }

    /// Attach the RGBA pixels of one pending animation frame.
    ///
    /// `number` is the frame number as the Kitty protocol counts frames. Frame
    /// 1 is the image itself, so animation frames start at 2; use
    /// [`PendingImage::complete`] for frame 1.
    ///
    /// If the completed frame is the one on screen, the image receives a new
    /// generation so renderers pick up the new pixels.
    pub fn complete_frame(
        &self,
        storage: &mut ImageStorage,
        number: u32,
        data: Vec<u8>,
    ) -> std::result::Result<(), Vec<u8>> {
        if number < 2 {
            return Err(data);
        }

        let Some(img) = storage.images.get_mut(&self.id) else {
            return Err(data);
        };
        if img.transmission != self.transmission {
            return Err(data);
        }
        let Some(anim) = img.animation.as_mut() else {
            return Err(data);
        };
        let Some(frame) = anim.frames.get_mut(number as usize - 2) else {
            return Err(data);
        };
        if !frame.is_pending() || data.len() != frame.pending_len {
            return Err(data);
        }

        frame.data = data;
        frame.pending_len = 0;
        let changed = anim.current_index == number - 1;

        if changed {
            storage.mark_image_content_changed(self.id);
        } else {
            storage.mark_mutated();
        }
        Ok(())
    }
}

/// A resolved relative placement chain: the chain's root (always pin or
/// virtual) and the accumulated cell offset from the root's origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedChain {
    /// The root placement's key.
    pub root_key: PlacementKey,
    /// The root placement.
    pub root: Placement,
    /// Accumulated horizontal cell offset.
    pub horizontal_offset: i32,
    /// Accumulated vertical cell offset.
    pub vertical_offset: i32,
}

/// The virtual placement a placeholder cell targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceholderTarget {
    /// The placement's key.
    pub key: PlacementKey,
    /// The placement value.
    pub placement: Placement,
}

/// A parent-resolution failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentError {
    /// The parent image (`P=`) does not exist.
    ParentImageNotFound,
    /// The parent image exists but the requested placement (`Q=`, or any
    /// placement when `Q` is omitted) does not.
    ParentPlacementNotFound,
    /// The placement refers to itself as its own parent.
    SelfParent,
    /// The parent chain loops back to the placement being created.
    Cycle,
    /// The parent chain exceeds the link limit.
    TooDeep,
    /// An ancestor in the chain no longer exists.
    AncestorNotFound,
}

/// Maximum number of parent links in a relative placement chain, matching the
/// minimum specified by Kitty and the actual limit at the time of writing.
pub const PARENT_CHAIN_LIMIT: usize = 8;

/// Maximum number of placements that can reference one image.
///
/// Upstream stores this in a 30-bit packed field; the port exposes it directly
/// but keeps the same ceiling.
pub const PLACEMENT_COUNT_LIMIT: u32 = (1 << 30) - 1;

/// The final active-area position a surviving placement pin must be restored
/// to once scrolled rows have settled.
///
/// Every [`ImageStorage::scroll_margins_begin`] must be paired with exactly one
/// [`ScrollMargins::end`] after the row operations complete.
pub struct ScrollMargins {
    restores: Vec<Restore>,
}

/// A single pin restoration.
#[derive(Debug, Clone, Copy)]
struct Restore {
    pin: PinId,
    x: CellCountInt,
    y: u32,
}

impl ScrollMargins {
    /// Reposition every recorded placement pin to its post-scroll position.
    ///
    /// Must be called exactly once, after the scroll's row operations complete.
    pub fn end(&mut self, pages: &mut PageList) {
        for restore in self.restores.drain(..) {
            if let Some(pin) = pages.pin(Point::Active(Coordinate {
                x: restore.x,
                y: restore.y,
            })) {
                *pages.pin_mut(restore.pin) = pin;
            }
        }
    }

    /// The number of pins that will be restored.
    pub fn len(&self) -> usize {
        self.restores.len()
    }

    /// True if there is nothing to restore.
    pub fn is_empty(&self) -> bool {
        self.restores.is_empty()
    }
}

/// An image storage is associated with a terminal screen (main or alternate)
/// and contains all transmitted images and placements.
pub struct ImageStorage {
    /// Change counter for anything that can affect how images are drawn. It
    /// also advances when placements only move, such as during scrolling or
    /// resizing. Consumers compare it with the last value they saw.
    pub dirty: u64,

    /// Generation stamp of the last content mutation. Zero means the storage
    /// has never been mutated. Never updated by scrolling or resizing.
    pub generation: u64,

    /// The storage generation at the end of the last `animation_tick` that
    /// found nothing to play. `None` if the last tick found something to play,
    /// or if no tick has run yet.
    pub animation_idle_generation: Option<u64>,

    /// The next automatically assigned image ID for transmissions without an
    /// ID or number. Starts mid-way through the `u32` range to stay clear of
    /// the low IDs client programs typically pick.
    pub next_image_id: u32,

    /// The next automatically assigned placement ID. Never user-facing.
    pub next_internal_placement_id: u32,

    /// The set of images that are currently known.
    pub images: HashMap<u32, Image>,

    /// The set of placements for loaded images.
    pub placements: HashMap<PlacementKey, Placement>,

    /// The chunked image or animation frame load in progress.
    pub loading: Option<super::graphics_image::LoadingImage>,

    /// The limits of what medium types are allowed for image loading.
    pub image_limits: Limits,

    /// The total bytes of image data that have been loaded.
    pub total_bytes: usize,

    /// The byte limit. If reached, the oldest images are evicted to make space.
    pub total_limit: usize,
}

impl Default for ImageStorage {
    fn default() -> Self {
        Self {
            dirty: 0,
            generation: 0,
            animation_idle_generation: None,
            next_image_id: 2_147_483_647,
            next_internal_placement_id: 0,
            images: HashMap::new(),
            placements: HashMap::new(),
            loading: None,
            image_limits: Limits::direct(),
            total_bytes: 0,
            total_limit: 320 * 1000 * 1000, // 320MB
        }
    }
}

impl ImageStorage {
    /// Release every image, placement, and in-progress load.
    pub fn deinit(&mut self, pages: &mut PageList) {
        if let Some(mut loading) = self.loading.take() {
            loading.deinit();
        }

        self.clear_placements(pages);
        self.images.clear();
    }

    /// Kitty image protocol is enabled if the limit is non-zero.
    pub fn enabled(&self) -> bool {
        self.total_limit != 0
    }

    /// Record a content mutation: marks the storage dirty and assigns a fresh
    /// generation stamp.
    ///
    /// Must be called by anything that changes the set of images or placements
    /// (or image contents). Do not call it when placements only move on screen;
    /// use [`ImageStorage::mark_dirty`] for those.
    pub fn mark_mutated(&mut self) {
        self.mark_dirty();
        self.generation = next_generation();
    }

    /// Record that placements may have moved on screen even though the images
    /// and placements themselves did not change. This advances [`Self::dirty`]
    /// and leaves [`Self::generation`] alone.
    pub fn mark_dirty(&mut self) {
        self.dirty = self.dirty.wrapping_add(1);
    }

    /// Set the limit in bytes for the total amount of image data that can be
    /// loaded. If the limit is lowered, images are evicted as needed. A zero
    /// limit disables the protocol and clears the storage.
    pub fn set_limit(&mut self, pages: &mut PageList, limit: usize) {
        // Special case disabling by quickly deleting everything.
        if limit == 0 {
            let image_limits = self.image_limits.clone();
            self.deinit(pages);
            *self = Self {
                image_limits,
                ..Self::default()
            };
            self.mark_mutated();
        }

        // If we are lowering the limit, check if we need to evict.
        if limit < self.total_bytes {
            let req_bytes = self.total_bytes - limit;
            let _ = self.evict_image(pages, req_bytes);
        }

        self.total_limit = limit;
    }

    /// The next ID to automatically assign to an image transmitted without an
    /// explicit ID. The result is never zero and never an ID currently in use.
    pub fn next_image_id(&mut self, mode: ImageIdMode) -> u32 {
        // Starting ID depends on mode.
        let mut id: u32 = match mode {
            // Starting from 1 matches Kitty. In the future we can cache a
            // low-water mark based on delete behavior.
            ImageIdMode::Explicit => 1,
            ImageIdMode::Implicit => self.next_image_id,
        };

        // `+ 2` because we can exceed the image count by one (the new ID).
        let count = self.images.len();
        for _ in 0..count + 2 {
            if id != 0 && !self.images.contains_key(&id) {
                break;
            }
            id = id.wrapping_add(1);
        }

        // Zero is never allowed.
        if id == 0 {
            id = 1;
        }

        // Keep track of the implicit counter for speed.
        if mode == ImageIdMode::Implicit {
            self.next_image_id = id.wrapping_add(1);
        }

        id
    }

    /// Add an image to the storage, automatically freeing any existing image
    /// with the same ID.
    ///
    /// Prefer [`ImageStorage::add_pending_image`] for pending data so the
    /// caller receives a completion ticket.
    pub fn add_image(&mut self, pages: &mut PageList, img: Image) -> StorageResult<()> {
        let new_len = img.data.len();
        let image_id = img.id;

        // If the image itself is over the limit, error immediately.
        if new_len > self.total_limit {
            return Err(StorageError::OutOfMemory);
        }

        // Credit an existing image's reservation before calculating the
        // replacement size. A completed live transmission replacing pending
        // snapshot metadata must reuse the reservation without evicting its own
        // ID.
        let old_len = self
            .images
            .get(&image_id)
            .map(Image::storage_size)
            .unwrap_or(0);
        debug_assert!(old_len <= self.total_bytes);

        // If this would put us over the limit, evict.
        let total_bytes = self.total_bytes - old_len + new_len;
        if total_bytes > self.total_limit {
            let req_bytes = total_bytes - self.total_limit;
            if !self.evict_image_except(pages, req_bytes, Some(image_id)) {
                return Err(StorageError::OutOfMemory);
            }
        }

        // Retransmitting a specific image ID replaces the old image and all of
        // its placements, as required by the protocol.
        if self.images.contains_key(&image_id) {
            self.remove_placements_by_image_id(pages, image_id);

            // Relative placements parented to the removed placements go too.
            let _ = self.remove_orphans(pages, false);

            // Replacing an image drops its animation frames with it.
            if let Some(mut old) = self.images.remove(&image_id) {
                self.total_bytes -= old_len;
                old.deinit();
            }
        }

        let mut img = img;
        img.metadata.placement_count = 0;
        self.total_bytes += new_len;
        self.images.insert(image_id, img);

        // Stamp the stored image with a fresh generation. The transmission
        // starts out with the same stamp and keeps it for the life of this
        // image.
        self.mark_mutated();
        let generation = self.generation;
        if let Some(stored) = self.images.get_mut(&image_id) {
            stored.generation = generation;
            stored.transmission = generation;
        }
        Ok(())
    }

    /// Add an image whose pixels have not arrived yet.
    ///
    /// [`Image::data`] must be [`Data::Pending`] with the length of the decoded
    /// pixels. Returns the ticket to attach those pixels later.
    pub fn add_pending_image(
        &mut self,
        pages: &mut PageList,
        img: Image,
    ) -> StorageResult<PendingImage> {
        debug_assert!(img.data.is_pending());
        let image_id = img.id;
        self.add_image(pages, img)?;
        let stored = self
            .images
            .get(&image_id)
            .expect("image vanished after add_image");
        Ok(PendingImage {
            id: stored.id,
            transmission: stored.transmission,
        })
    }

    /// Add a placement for an existing image.
    ///
    /// The caller must verify in advance that the image exists. On success the
    /// storage owns `p`; on error the caller retains ownership. The storage
    /// owns any tracked pin in `p` and in the placement it replaces.
    pub fn add_placement(
        &mut self,
        pages: &mut PageList,
        image_id: u32,
        placement_id: u32,
        p: Placement,
    ) -> StorageResult<()> {
        debug_assert!(self.images.contains_key(&image_id));

        // Take the opportunity to reap garbage placements (ones whose tracked
        // content disappeared off scrollback).
        self.reap_garbage_placements(pages);

        // A zero placement ID is assigned an internal ID so multiple
        // placements may exist for one image. Non-zero IDs are external and
        // unique per (image, placement) pair.
        let key = PlacementKey {
            image_id,
            placement_id: if placement_id == 0 {
                let id = self.next_internal_placement_id;
                self.next_internal_placement_id = self.next_internal_placement_id.wrapping_add(1);
                PlacementId::internal(id)
            } else {
                PlacementId::external(placement_id)
            },
        };

        if let Some(old) = self.placements.get(&key) {
            old.deinit(pages);
        } else {
            let img = self
                .images
                .get_mut(&image_id)
                .expect("placement image disappeared");
            if img.metadata.placement_count >= PLACEMENT_COUNT_LIMIT {
                return Err(StorageError::OutOfMemory);
            }
            img.metadata.placement_count += 1;
        }

        self.placements.insert(key, p);

        // This always mutates.
        self.mark_mutated();
        Ok(())
    }

    /// Adjust placements for a scroll of the terminal's scrolling region by
    /// `delta` rows (negative moves content up).
    ///
    /// Placements entirely inside the scrolling region move with the content
    /// and are clipped when the move would extend them past a margin (deleted
    /// when fully clipped). Every other placement (straddling a margin outside
    /// the region, or in the scrollback) must not move at all.
    ///
    /// This records the desired final position of every placement up front; the
    /// returned [`ScrollMargins`] repositions the pins in [`ScrollMargins::end`]
    /// once the rows have settled, making the result independent of how the row
    /// operation moved pins.
    ///
    /// Callers must skip this entirely when the scrolling region is the full
    /// screen: a full-screen scroll moves placements with their anchored rows
    /// (possibly into the scrollback) via pin tracking, matching Kitty's
    /// marginless scroll behavior.
    pub fn scroll_margins_begin(
        &mut self,
        pages: &mut PageList,
        region: ScrollRegion,
        metrics: &CellMetrics,
        delta: isize,
        op: ScrollOp,
    ) -> ScrollMargins {
        let mut result = ScrollMargins {
            restores: Vec::new(),
        };
        let mut mutated = false;

        let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
        for key in keys {
            let mut p = match self.placements.get(&key) {
                Some(p) => *p,
                None => continue,
            };

            // Virtual placements follow their placeholder cells and relative
            // placements follow their parents, so neither is adjusted by
            // scrolls.
            let pin_id = match p.location {
                Location::Pin(id) => id,
                Location::Virtual | Location::Relative(_) => continue,
            };

            let pin = pages.pin_get(pin_id);

            // Pruned placements are reaped by reap_garbage_placements.
            if pin.garbage {
                continue;
            }

            // Placements anchored outside the active area (scrollback) are
            // never touched by a scroll within the margins.
            let Some(coord) = pages.point_from_pin(Tag::Active, pin).map(Point::coord) else {
                continue;
            };
            let y = i64::from(coord.y);

            // An in-place operation does not touch pins anchored outside the
            // region rows, and such a placement can never be entirely inside.
            if op == ScrollOp::InPlace && (y < region.top || y > region.bottom) {
                continue;
            }

            // The final position defaults to unmoved; restoring the pin here
            // stops the row operation from dragging the placement around.
            let mut final_y = y;
            let mut removed = false;

            'inside: {
                let Some(image) = self.images.get(&key.image_id) else {
                    break 'inside;
                };
                let grid = p.grid_size(image, metrics);

                // Unknown geometry means we cannot consider the placement
                // contained.
                if grid.rows == 0 || grid.cols == 0 {
                    break 'inside;
                }

                // Only placements entirely within the scrolling region move.
                if y < region.top || y + i64::from(grid.rows) - 1 > region.bottom {
                    break 'inside;
                }
                let x = i64::from(coord.x);
                if x < region.left
                    || (x + i64::from(grid.cols) - 1).min(i64::from(metrics.cols) - 1)
                        > region.right
                {
                    break 'inside;
                }

                let new_y = y + delta as i64;
                let rows = i64::from(grid.rows);
                let top_clip = (region.top - new_y).max(0);
                let bottom_clip = (new_y + rows - 1 - region.bottom).max(0);

                let visible = 'clip: {
                    if top_clip >= rows || bottom_clip >= rows {
                        break 'clip false;
                    }

                    if top_clip > 0 {
                        if !p.clip_top(image, metrics, top_clip as u32, grid.rows) {
                            break 'clip false;
                        }
                        mutated = true;
                        final_y = region.top;
                        break 'clip true;
                    }

                    if bottom_clip > 0
                        && !p.clip_bottom(image, metrics, bottom_clip as u32, grid.rows)
                    {
                        break 'clip false;
                    }
                    if bottom_clip > 0 {
                        mutated = true;
                    }

                    final_y = new_y;
                    break 'clip true;
                };

                // Scrolled or clipped entirely out of the region: the
                // placement is deleted. The image itself is retained.
                if !visible {
                    self.remove_placement(pages, key);
                    mutated = true;
                    removed = true;
                    break 'inside;
                }

                // Persist any source-rectangle/row changes made by clipping.
                self.placements.insert(key, p);
            }

            if removed {
                continue;
            }

            result.restores.push(Restore {
                pin: pin_id,
                x: pin.x,
                y: final_y.max(0) as u32,
            });
        }

        if mutated {
            // Placements deleted by clipping may orphan relative placements.
            let _ = self.remove_orphans(pages, false);
            self.mark_mutated();
        }

        result
    }

    /// Remove pin-backed placements anchored in the history rows that
    /// `PageList::erase_history` is about to erase, from the top of history
    /// through `bl` (or all of history if `None`).
    ///
    /// This must be called before the rows are erased: afterward the tracked
    /// pins have moved to the top-left of the retained rows and are
    /// indistinguishable from placements that were already there.
    pub fn erase_history(&mut self, pages: &mut PageList, bl: Option<Point>) {
        let history_rows = pages.total_rows.saturating_sub(usize::from(pages.rows));
        if history_rows == 0 {
            return;
        }
        let limit: usize = match bl {
            None => history_rows - 1,
            Some(pt) => {
                let Some(bl_pin) = pages.pin(pt) else {
                    return;
                };
                let Some(bl_pt) = pages.point_from_pin(Tag::History, bl_pin) else {
                    return;
                };
                bl_pt.coord().y as usize
            }
        };

        let keys: Vec<PlacementKey> = self
            .placements
            .iter()
            .filter_map(|(key, p)| {
                let Location::Pin(id) = p.location else {
                    return None;
                };
                let pin = pages.pin_get(id);
                let pt = pages.point_from_pin(Tag::History, pin)?;
                (pt.coord().y as usize <= limit).then_some(*key)
            })
            .collect();
        if keys.is_empty() {
            return;
        }

        for key in keys {
            self.remove_placement(pages, key);
        }
        let _ = self.remove_orphans(pages, false);
        self.mark_mutated();
    }

    /// Clear placements intersecting the active screen, then reclaim every
    /// image with no remaining placement.
    ///
    /// Unlike protocol `d=A`, a terminal clear also reclaims images that were
    /// already unplaced.
    pub fn clear_screen(&mut self, pages: &mut PageList, metrics: &CellMetrics) {
        let placements_before = self.placements.len();
        let images_before = self.images.len();

        // Orphaned relative placements must be reaped before the image sweep so
        // that their images are reclaimable too.
        self.delete_visible_placements(pages, metrics, true);
        let _ = self.remove_orphans(pages, false);
        let image_ids: Vec<u32> = self.images.keys().copied().collect();
        for image_id in image_ids {
            self.delete_if_unused(image_id);
        }

        if self.placements.len() != placements_before || self.images.len() != images_before {
            self.mark_mutated();
        }
    }

    /// Apply a Kitty delete command.
    ///
    /// `cursor` is the active-area cursor position used by `IntersectCursor`;
    /// pass [`Point::Active`] coordinates.
    pub fn delete(
        &mut self,
        pages: &mut PageList,
        metrics: &CellMetrics,
        cursor: Point,
        action: DeleteAction,
    ) {
        // Deletes only ever remove placements/images, so comparing counts
        // before and after tells us whether anything changed.
        let placements_before = self.placements.len();
        let images_before = self.images.len();

        match action {
            DeleteAction::All { delete } => {
                self.delete_visible_placements(pages, metrics, delete);
            }

            DeleteAction::Id {
                delete,
                image_id,
                placement_id,
            } => self.delete_by_id(pages, image_id, placement_id, delete),

            DeleteAction::Newest {
                delete,
                image_number,
                placement_id,
            } => {
                if let Some(image_id) = self.image_by_number(image_number).map(|image| image.id) {
                    self.delete_by_id(pages, image_id, placement_id, delete);
                }
            }

            DeleteAction::IntersectCursor { delete } => {
                self.delete_intersecting(pages, metrics, cursor, delete, None);
            }

            DeleteAction::IntersectCell { delete, x, y } => {
                if x == 0 || y == 0 {
                    return;
                }
                let (Ok(x), Ok(y)) = (CellCountInt::try_from(x - 1), CellCountInt::try_from(y - 1))
                else {
                    return;
                };
                self.delete_intersecting(
                    pages,
                    metrics,
                    Point::Active(Coordinate { x, y: u32::from(y) }),
                    delete,
                    None,
                );
            }

            DeleteAction::IntersectCellZ { delete, x, y, z } => {
                if x == 0 || y == 0 {
                    return;
                }
                let (Ok(x), Ok(y)) = (CellCountInt::try_from(x - 1), CellCountInt::try_from(y - 1))
                else {
                    return;
                };
                self.delete_intersecting(
                    pages,
                    metrics,
                    Point::Active(Coordinate { x, y: u32::from(y) }),
                    delete,
                    Some(z),
                );
            }

            DeleteAction::Column { delete, x } => {
                if x == 0 {
                    return;
                }
                let x = x - 1;
                let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
                for key in keys {
                    let Some(image) = self.images.get(&key.image_id) else {
                        continue;
                    };
                    let Some(p) = self.placements.get(&key).copied() else {
                        continue;
                    };
                    let Some(rect) = p.rect(image, pages, metrics) else {
                        continue;
                    };
                    if u32::from(rect.top_left.x) <= x && u32::from(rect.bottom_right.x) >= x {
                        self.remove_placement(pages, key);
                        if delete {
                            self.delete_if_unused(key.image_id);
                        }
                    }
                }
            }

            DeleteAction::Row { delete, y } => {
                if y == 0 {
                    return;
                }
                // `y` is in active coordinates; convert it to a pin so we can
                // compare by page offsets.
                let Ok(y) = CellCountInt::try_from(y - 1) else {
                    return;
                };
                let Some(target_pin) = pages.pin(Point::Active(Coordinate {
                    x: 0,
                    y: u32::from(y),
                })) else {
                    return;
                };

                let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
                for key in keys {
                    let Some(image) = self.images.get(&key.image_id) else {
                        continue;
                    };
                    let Some(p) = self.placements.get(&key).copied() else {
                        continue;
                    };
                    let Some(rect) = p.rect(image, pages, metrics) else {
                        continue;
                    };

                    // Copy the pin to be at least at the top-left x.
                    let mut target_pin_copy = target_pin;
                    target_pin_copy.x = rect.top_left.x;
                    if pages.pin_is_between(target_pin_copy, rect.top_left, rect.bottom_right) {
                        self.remove_placement(pages, key);
                        if delete {
                            self.delete_if_unused(key.image_id);
                        }
                    }
                }
            }

            DeleteAction::Z { delete, z } => {
                let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
                for key in keys {
                    let Some(p) = self.placements.get(&key).copied() else {
                        continue;
                    };
                    match p.location {
                        // Relative placements carry their own z value and are
                        // matched by z deletes just like Kitty does.
                        Location::Pin(_) | Location::Relative(_) => {}
                        // Virtual placeholders cannot delete by z.
                        Location::Virtual => continue,
                    }
                    if p.z == z {
                        self.remove_placement(pages, key);
                        if delete {
                            self.delete_if_unused(key.image_id);
                        }
                    }
                }
            }

            DeleteAction::Range {
                delete,
                first,
                last,
            } => {
                // Both bounds default to zero. An inverted range or a zero
                // upper bound selects nothing: image IDs are never zero.
                if last != 0 && first <= last {
                    let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
                    for key in keys {
                        if key.image_id < first || key.image_id > last {
                            continue;
                        }
                        self.remove_placement(pages, key);
                    }

                    if delete {
                        let image_ids: Vec<u32> = self.images.keys().copied().collect();
                        for image_id in image_ids {
                            if image_id >= first && image_id <= last {
                                self.delete_if_unused(image_id);
                            }
                        }
                    }
                }
            }

            DeleteAction::AnimationFrames(v) => {
                self.delete_animation_frame(pages, v);
            }
        }

        // Deleting placements orphans any relative placements parented to them
        // (transitively). An uppercase delete also frees any image the cascade
        // leaves without placements.
        let delete_unused = action.deletes_images();
        let _ = self.remove_orphans(pages, delete_unused);

        if self.placements.len() != placements_before || self.images.len() != images_before {
            self.mark_mutated();
        }
    }

    /// Convenience wrapper for `d=a`/`d=A`.
    pub fn delete_all(
        &mut self,
        pages: &mut PageList,
        metrics: &CellMetrics,
        cursor: Point,
        delete_images: bool,
    ) {
        self.delete(
            pages,
            metrics,
            cursor,
            DeleteAction::All {
                delete: delete_images,
            },
        );
    }

    /// Resolve and validate the parent reference (`P=`/`Q=`) of a relative
    /// placement, returning the concrete key of the parent placement.
    ///
    /// `child` is the key of the placement being created when it is
    /// addressable (an explicit placement ID); `None` for placements that will
    /// receive a fresh internal ID.
    pub fn resolve_parent(
        &mut self,
        pages: &mut PageList,
        child: Option<PlacementKey>,
        parent_image_id: u32,
        parent_placement_id: u32,
    ) -> std::result::Result<PlacementKey, ParentError> {
        // Reap placements whose content has been pruned before resolving: a
        // pruned parent must be reported as missing, not accepted and then
        // immediately reaped by add_placement's own sweep.
        self.reap_garbage_placements(pages);

        if !self.images.contains_key(&parent_image_id) {
            return Err(ParentError::ParentImageNotFound);
        }

        let parent = if parent_placement_id > 0 {
            // An explicit parent placement ID selects exactly that placement.
            let key = PlacementKey {
                image_id: parent_image_id,
                placement_id: PlacementId::external(parent_placement_id),
            };
            if !self.placements.contains_key(&key) {
                return Err(ParentError::ParentPlacementNotFound);
            }
            key
        } else {
            // No Q: pick a placement of the parent image by
            // PlacementId::preferred_over so the choice is stable.
            let mut best: Option<PlacementId> = None;
            for key in self.placements.keys() {
                if key.image_id != parent_image_id {
                    continue;
                }
                let id = key.placement_id;
                match best {
                    None => best = Some(id),
                    Some(b) => {
                        if id.preferred_over(b) {
                            best = Some(id);
                        }
                    }
                }
            }
            PlacementKey {
                image_id: parent_image_id,
                placement_id: best.ok_or(ParentError::ParentPlacementNotFound)?,
            }
        };

        // A placement cannot be its own parent. This must be checked before the
        // chain walk so it reports SelfParent, not Cycle.
        if let Some(child) = child
            && parent == child
        {
            return Err(ParentError::SelfParent);
        }

        // Walk the would-be ancestor chain. `depth` counts parent links,
        // starting at one for the link being created.
        let mut depth: usize = 1;
        let mut key = parent;
        loop {
            if let Some(child) = child
                && key == child
            {
                return Err(ParentError::Cycle);
            }
            let p = self
                .placements
                .get(&key)
                .ok_or(ParentError::AncestorNotFound)?;
            let rel = match p.location {
                Location::Relative(rel) => rel,
                // A pin or virtual placement is the chain root.
                Location::Pin(_) | Location::Virtual => break,
            };
            if depth >= PARENT_CHAIN_LIMIT {
                return Err(ParentError::TooDeep);
            }
            depth += 1;
            key = rel.parent;
        }

        Ok(parent)
    }

    /// Resolve a relative placement's parent chain to its root, accumulating
    /// the cell offsets of every link.
    ///
    /// Returns `None` when the chain is broken or too deep.
    pub fn resolve_chain(&self, rel: Relative) -> Option<ResolvedChain> {
        let mut horizontal = rel.horizontal_offset;
        let mut vertical = rel.vertical_offset;
        let mut key = rel.parent;
        let mut depth: usize = 1;
        loop {
            let p = self.placements.get(&key)?;
            match p.location {
                Location::Relative(parent_rel) => {
                    if depth >= PARENT_CHAIN_LIMIT {
                        return None;
                    }
                    depth += 1;
                    horizontal = horizontal.saturating_add(parent_rel.horizontal_offset);
                    vertical = vertical.saturating_add(parent_rel.vertical_offset);
                    key = parent_rel.parent;
                }

                Location::Pin(_) | Location::Virtual => {
                    return Some(ResolvedChain {
                        root_key: key,
                        root: *p,
                        horizontal_offset: horizontal,
                        vertical_offset: vertical,
                    });
                }
            }
        }
    }

    /// The virtual placement a unicode placeholder cell referencing this
    /// image/placement ID pair targets, or `None` if there is none.
    ///
    /// A zero placement ID targets one of the image's virtual placements,
    /// chosen by [`PlacementId::preferred_over`] so the choice is stable.
    pub fn placeholder_target(
        &self,
        image_id: u32,
        placement_id: u32,
    ) -> Option<PlaceholderTarget> {
        if placement_id > 0 {
            let key = PlacementKey {
                image_id,
                placement_id: PlacementId::external(placement_id),
            };
            let p = self.placements.get(&key)?;
            if p.location != Location::Virtual {
                return None;
            }
            return Some(PlaceholderTarget { key, placement: *p });
        }

        let mut best: Option<PlacementKey> = None;
        for (key, p) in &self.placements {
            if key.image_id != image_id || p.location != Location::Virtual {
                continue;
            }
            match best {
                None => best = Some(*key),
                Some(b) => {
                    if key.placement_id.preferred_over(b.placement_id) {
                        best = Some(*key);
                    }
                }
            }
        }

        let key = best?;
        Some(PlaceholderTarget {
            key,
            placement: *self.placements.get(&key)?,
        })
    }

    /// Get an image by its ID.
    pub fn image_by_id(&self, image_id: u32) -> Option<&Image> {
        self.images.get(&image_id)
    }

    /// Get an image by its number, returning the most recently transmitted.
    pub fn image_by_number(&self, image_number: u32) -> Option<&Image> {
        let mut newest: Option<&Image> = None;
        for image in self.images.values() {
            if image.number != image_number {
                continue;
            }
            if newest.is_none_or(|newest| image.transmission > newest.transmission) {
                newest = Some(image);
            }
        }
        newest
    }

    /// Get an image by ID or, when the ID is zero, by the newest image with the
    /// given number.
    pub fn image_by_id_or_number(&self, image_id: u32, image_number: u32) -> Option<&Image> {
        if image_id != 0 {
            return self.images.get(&image_id);
        }
        self.image_by_number(image_number)
    }

    /// Get a mutable image by ID or, when the ID is zero, by the newest image
    /// with the given number.
    ///
    /// Used by the animation commands, which mutate images in place. The borrow
    /// is invalidated by any operation that adds or removes images.
    pub fn image_ptr_by_id_or_number(
        &mut self,
        image_id: u32,
        image_number: u32,
    ) -> Option<&mut Image> {
        if image_id != 0 {
            return self.images.get_mut(&image_id);
        }

        let mut newest: Option<(u32, u64)> = None;
        for (id, image) in &self.images {
            if image.number != image_number {
                continue;
            }
            if newest.is_none_or(|(_, transmission)| image.transmission > transmission) {
                newest = Some((*id, image.transmission));
            }
        }
        let (id, _) = newest?;
        self.images.get_mut(&id)
    }

    /// Record that the displayed content of an image changed without the image
    /// being re-added: marks the storage mutated and stamps the image with the
    /// fresh generation.
    pub fn mark_image_content_changed(&mut self, image_id: u32) {
        self.mark_mutated();
        let generation = self.generation;
        if let Some(img) = self.images.get_mut(&image_id) {
            img.generation = generation;
        }
    }

    /// Convert a stored image's base data to RGBA in place, adjusting byte
    /// accounting.
    ///
    /// All animation composition happens in RGBA; this is called before the
    /// first composition into an image. The pixels are visually unchanged but
    /// the stored representation changed, so the image is stamped with a fresh
    /// generation.
    pub fn convert_image_to_rgba(&mut self, image_id: u32) -> StorageResult<()> {
        let Some(img) = self.images.get(&image_id) else {
            return Ok(());
        };
        if img.format == Format::Rgba {
            return Ok(());
        }
        let Some(old) = img.data.bytes() else {
            return Ok(());
        };

        let rgba = rgba_from_format(img.format, old);
        let old_len = old.len();

        let img = self
            .images
            .get_mut(&image_id)
            .expect("image vanished during conversion");
        debug_assert!(old_len <= self.total_bytes);
        self.total_bytes -= old_len;
        self.total_bytes += rgba.len();
        img.data = Data::Complete(rgba);
        img.format = Format::Rgba;

        self.mark_image_content_changed(image_id);
        Ok(())
    }

    /// Reserve `bytes` of storage for animation frame data belonging to
    /// `image_id`, evicting other images if needed.
    ///
    /// On success the caller owns the reservation and must either attach the
    /// frame data to the image or call
    /// [`ImageStorage::release_animation_bytes`].
    pub fn reserve_animation_bytes(
        &mut self,
        pages: &mut PageList,
        image_id: u32,
        bytes: usize,
    ) -> StorageResult<()> {
        if bytes > self.total_limit {
            return Err(StorageError::OutOfMemory);
        }

        let total_bytes = self.total_bytes + bytes;
        if total_bytes > self.total_limit {
            let req_bytes = total_bytes - self.total_limit;
            // Excess this large cannot be recovered by evicting other images.
            if req_bytes > self.total_limit {
                return Err(StorageError::OutOfMemory);
            }
            if !self.evict_image_except(pages, req_bytes, Some(image_id)) {
                return Err(StorageError::OutOfMemory);
            }
        }

        self.total_bytes += bytes;
        Ok(())
    }

    /// Release a reservation made by [`ImageStorage::reserve_animation_bytes`],
    /// or credit bytes freed by deleting animation frame data.
    pub fn release_animation_bytes(&mut self, bytes: usize) {
        assert!(bytes <= self.total_bytes);
        self.total_bytes -= bytes;
    }

    /// Advance every running animation to the frame that should be displayed at
    /// `now_ms` and report when the next frame change is due, as a delay in
    /// milliseconds relative to `now_ms`.
    ///
    /// `None` means no running animation needs a future tick. When nothing is
    /// playing and the storage has not changed since the last tick, this
    /// returns `None` right away instead of walking every image.
    pub fn animation_tick(&mut self, now_ms: u64) -> Option<u64> {
        // Nothing changed since the last tick found nothing to play.
        if self.animation_idle_generation == Some(self.generation) {
            return None;
        }

        let mut min_delay: Option<u64> = None;
        let image_ids: Vec<u32> = self.images.keys().copied().collect();

        for image_id in image_ids {
            let advanced = {
                let Some(img) = self.images.get_mut(&image_id) else {
                    continue;
                };

                // The gates below mirror Kitty's image_is_animatable.

                // No animation state was ever attached (plain image).
                if img.animation.is_none() {
                    continue;
                }
                // Unplaced images don't animate.
                if img.metadata.placement_count == 0 {
                    continue;
                }
                // The base pixel data has not arrived yet.
                if img.data.is_pending() {
                    continue;
                }

                let Some(anim) = img.animation.as_mut() else {
                    continue;
                };

                // Stopped is the initial state: frames only change
                // client-driven.
                if anim.state == super::graphics_animation::State::Stopped {
                    continue;
                }
                // Only the root frame exists.
                if anim.frames.is_empty() {
                    continue;
                }
                // Playback waits until every frame's pixels have arrived.
                if anim.has_pending_frames() {
                    continue;
                }
                // A zero total duration means no frame can ever be displayed.
                if anim.duration_ms() == 0 {
                    continue;
                }
                // A finite loop budget that ran out froze playback for good.
                if anim.max_loops > 0 && anim.current_loop >= anim.max_loops {
                    continue;
                }

                let shown_at = match anim.frame_shown_at_ms {
                    // First tick since playback started (or since the frame
                    // changed through another path): the gap starts now.
                    None => now_ms,
                    // A timestamp from the future means the caller's clock
                    // restarted; re-anchor rather than stalling.
                    Some(at) if at > now_ms => now_ms,
                    Some(at) => at,
                };
                anim.frame_shown_at_ms = Some(shown_at);

                // The current frame is replaced once its gap has elapsed. We
                // advance at most one displayed frame per tick with no
                // catch-up.
                let mut next_at =
                    shown_at.saturating_add(u64::from(anim.gap_at(anim.current_index)));
                let mut advanced = false;
                if now_ms >= next_at {
                    let count = anim.frame_count();
                    let mut idx = anim.current_index;
                    let mut park = false;
                    loop {
                        let next = (idx + 1) % count;
                        if next == 0 {
                            // Wrapping past the last frame back to the root. A
                            // loading-state animation refuses the wrap.
                            if anim.state == super::graphics_animation::State::Loading {
                                park = true;
                                break;
                            }

                            // Each wrap completes a loop; a finite budget that
                            // just ran out parks on the last frame.
                            anim.current_loop += 1;
                            if anim.max_loops > 0 && anim.current_loop >= anim.max_loops {
                                park = true;
                                break;
                            }
                        }
                        idx = next;
                        if anim.gap_at(idx) != 0 {
                            break;
                        }
                    }

                    if !park {
                        // Show the chosen frame: restart its gap timer and
                        // stamp a fresh generation so consumers pick up the new
                        // pixels.
                        anim.current_index = idx;
                        anim.frame_shown_at_ms = Some(now_ms);
                        advanced = true;
                        next_at = now_ms.saturating_add(u64::from(anim.gap_at(idx)));
                    }
                }

                // Schedule the next tick. A parked animation left `next_at` in
                // the past and so never schedules one.
                if next_at > now_ms {
                    let delay = next_at - now_ms;
                    min_delay = Some(match min_delay {
                        Some(m) => m.min(delay),
                        None => delay,
                    });
                }

                advanced
            };

            // Deferred until the mutable animation borrow ends.
            if advanced {
                self.mark_image_content_changed(image_id);
            }
        }

        // Remember the generation only when nothing is playing. We read it
        // after the loop because showing a new frame changes it.
        self.animation_idle_generation = if min_delay.is_none() {
            Some(self.generation)
        } else {
            None
        };

        min_delay
    }

    /// Delete only non-virtual placements that intersect the active screen.
    fn delete_visible_placements(
        &mut self,
        pages: &mut PageList,
        metrics: &CellMetrics,
        delete_unused: bool,
    ) {
        let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
        for key in keys {
            let Some(p) = self.placements.get(&key).copied() else {
                continue;
            };
            let pin = match p.location {
                Location::Pin(id) => pages.pin_get(id),
                // Virtual placements are never selected by visible deletes;
                // relative placements are removed with their parents.
                Location::Virtual | Location::Relative(_) => continue,
            };
            if pin.garbage {
                continue;
            }

            // Placements anchored in the active area are necessarily visible.
            // Only compute their extent when the anchor is already in history
            // and the bottom edge may still intersect the active area.
            if pages.point_from_pin(Tag::Active, pin).is_none() {
                let Some(image) = self.images.get(&key.image_id) else {
                    continue;
                };
                let Some(rect) = p.rect(image, pages, metrics) else {
                    continue;
                };
                if pages
                    .point_from_pin(Tag::Active, rect.bottom_right)
                    .is_none()
                {
                    continue;
                }
            }

            self.remove_placement(pages, key);
            if delete_unused {
                self.delete_if_unused(key.image_id);
            }
        }
    }

    /// Delete placements matching an exact image ID and optional placement ID.
    fn delete_by_id(
        &mut self,
        pages: &mut PageList,
        image_id: u32,
        placement_id: u32,
        delete_unused: bool,
    ) {
        let mut matched = placement_id == 0;

        if placement_id == 0 {
            self.remove_placements_by_image_id(pages, image_id);
        } else {
            let key = PlacementKey {
                image_id,
                placement_id: PlacementId::external(placement_id),
            };
            if self.placements.contains_key(&key) {
                self.remove_placement(pages, key);
                matched = true;
            }
        }

        // A placement ID narrows the selection too, so an unmatched selector
        // must not free otherwise-unreferenced image data.
        if delete_unused && matched {
            self.delete_if_unused(image_id);
        }
    }

    /// Delete an animation frame (`d=f`/`d=F`).
    fn delete_animation_frame(&mut self, pages: &mut PageList, v: AnimationFrames) {
        if v.image_id == 0 && v.image_number == 0 {
            return;
        }
        let Some(image_id) = self
            .image_by_id_or_number(v.image_id, v.image_number)
            .map(|image| image.id)
        else {
            return;
        };

        let has_frames = self
            .images
            .get(&image_id)
            .and_then(|img| img.animation.as_ref())
            .is_some_and(|anim| !anim.frames.is_empty());

        if !has_frames {
            // Not (or no longer) an animation. An uppercase delete removes the
            // entire image, even when it still has placements.
            if !v.delete {
                return;
            }
            self.remove_placements_by_image_id(pages, image_id);
            if let Some(mut img) = self.images.remove(&image_id) {
                self.total_bytes -= img.storage_size();
                img.deinit();
            }
            return;
        }

        // An outcome is applied after the mutable image borrow ends.
        let mut content_changed = false;
        let mut mutated = false;

        {
            let img = self
                .images
                .get_mut(&image_id)
                .expect("animation image disappeared");
            let mut anim = img
                .animation
                .take()
                .expect("animation disappeared during delete");

            // Clamp the frame number: zero selects the root and values past the
            // end select the last frame.
            let count = anim.frame_count();
            let mut number = v.frame.min(count);
            if number == 0 {
                number = 1;
            }

            if number == 1 {
                // Deleting the root frame promotes frame 2 to root. The
                // promoted frame's bytes stay reserved and only the old root
                // data is freed.
                let old_len = img.data.len();
                debug_assert!(old_len <= self.total_bytes);
                self.total_bytes -= old_len;
                img.data.deinit();
                let promoted = anim.frames.remove(0);
                img.data = if promoted.is_pending() {
                    Data::Pending(promoted.pending_len)
                } else {
                    Data::Complete(promoted.data)
                };
                anim.root_gap_ms = promoted.gap_ms;
            } else {
                let removed = anim.frames.remove(number as usize - 2);
                let removed_len = removed.storage_size();
                debug_assert!(removed_len <= self.total_bytes);
                self.total_bytes -= removed_len;
            }

            // Fix up the current frame.
            let removed_idx = if number == 1 { 0 } else { number - 2 };
            let remaining = anim.frames.len() as u32;
            if anim.current_index > remaining {
                anim.current_index = remaining;
                anim.frame_shown_at_ms = None;
                content_changed = true;
            } else if removed_idx == anim.current_index {
                anim.frame_shown_at_ms = None;
                content_changed = true;
            } else {
                if removed_idx < anim.current_index {
                    anim.current_index -= 1;
                }
                mutated = true;
            }

            img.animation = Some(anim);
        }

        if content_changed {
            self.mark_image_content_changed(image_id);
        } else if mutated {
            self.mark_mutated();
        }
    }

    /// Delete an image if it has no placements.
    fn delete_if_unused(&mut self, image_id: u32) {
        let Some(img) = self.images.get(&image_id) else {
            return;
        };
        if img.metadata.placement_count > 0 {
            return;
        }

        let img = self
            .images
            .remove(&image_id)
            .expect("image vanished during delete");
        self.total_bytes -= img.storage_size();
        let mut img = img;
        img.deinit();
    }

    /// Delete all placements intersecting a screen point, optionally filtered
    /// by z-index.
    fn delete_intersecting(
        &mut self,
        pages: &mut PageList,
        metrics: &CellMetrics,
        p: Point,
        delete_unused: bool,
        z: Option<i32>,
    ) {
        // Convert the target point to a pin for comparison.
        let Some(target_pin) = pages.pin(p) else {
            return;
        };

        let keys: Vec<PlacementKey> = self.placements.keys().copied().collect();
        for key in keys {
            let Some(image) = self.images.get(&key.image_id) else {
                continue;
            };
            let Some(placement) = self.placements.get(&key).copied() else {
                continue;
            };
            let Some(rect) = placement.rect(image, pages, metrics) else {
                continue;
            };
            if !rect.contains(pages, target_pin) {
                continue;
            }
            if let Some(z) = z
                && placement.z != z
            {
                continue;
            }
            self.remove_placement(pages, key);
            if delete_unused {
                self.delete_if_unused(key.image_id);
            }
        }
    }

    /// Evict images to make space for `req` bytes.
    fn evict_image(&mut self, pages: &mut PageList, req: usize) -> bool {
        self.evict_image_except(pages, req, None)
    }

    /// Evict images while preserving `exclude_id`, used when replacing an
    /// existing image whose old reservation has already been credited.
    fn evict_image_except(
        &mut self,
        pages: &mut PageList,
        req: usize,
        exclude_id: Option<u32>,
    ) -> bool {
        assert!(req <= self.total_limit);

        let images_before = self.images.len();
        let mut evicted: usize = 0;
        let mut success = true;

        while evicted < req {
            // Lower tuples are evicted first:
            //   0: transient, unused
            //   1: not transient, unused
            //   2: transient, used
            //   3: not transient, used
            let mut best: Option<(u8, u64, u32)> = None;
            for image in self.images.values() {
                if exclude_id == Some(image.id) {
                    continue;
                }
                let priority = u8::from(!image.metadata.transient)
                    + if image.metadata.placement_count > 0 {
                        2
                    } else {
                        0
                    };
                let candidate = (priority, image.transmission, image.id);
                if best.is_none_or(|best| candidate < best) {
                    best = Some(candidate);
                }
            }
            let Some((_, _, candidate_id)) = best else {
                success = false;
                break;
            };

            self.remove_placements_by_image_id(pages, candidate_id);

            let image_len = self
                .images
                .get(&candidate_id)
                .map(Image::storage_size)
                .unwrap_or(0);
            evicted += image_len;
            self.total_bytes -= image_len;

            if let Some(mut img) = self.images.remove(&candidate_id) {
                img.deinit();
            }
        }

        // Evicting anything is a content mutation. Evicted placements can also
        // orphan relative placements of other images, which must be reaped.
        if self.images.len() != images_before {
            let _ = self.remove_orphans(pages, false);
            self.mark_mutated();
        }

        success
    }

    /// Remove every placement belonging to an image.
    fn remove_placements_by_image_id(&mut self, pages: &mut PageList, image_id: u32) {
        let keys: Vec<PlacementKey> = self
            .placements
            .keys()
            .copied()
            .filter(|key| key.image_id == image_id)
            .collect();
        for key in keys {
            self.remove_placement(pages, key);
        }
    }

    /// Remove a placement by key, releasing its tracked pin and keeping the
    /// image's placement count in sync.
    fn remove_placement(&mut self, pages: &mut PageList, key: PlacementKey) {
        let Some(p) = self.placements.remove(&key) else {
            return;
        };
        p.deinit(pages);
        if let Some(img) = self.images.get_mut(&key.image_id) {
            debug_assert!(img.metadata.placement_count > 0);
            img.metadata.placement_count = img.metadata.placement_count.saturating_sub(1);
        }
    }

    /// Remove relative placements whose parent placement no longer exists.
    ///
    /// Chains can be several links deep, so this loops until a pass removes
    /// nothing to take out entire orphaned subtrees. Returns true if anything
    /// was removed. If `delete_unused` is true, an image left without
    /// placements is freed as well (uppercase delete semantics).
    fn remove_orphans(&mut self, pages: &mut PageList, delete_unused: bool) -> bool {
        let mut removed_any = false;
        loop {
            let orphan = self
                .placements
                .iter()
                .find_map(|(key, p)| match p.location {
                    Location::Relative(rel) if !self.placements.contains_key(&rel.parent) => {
                        Some(*key)
                    }
                    _ => None,
                });
            let Some(key) = orphan else {
                break;
            };

            let image_id = key.image_id;
            self.remove_placement(pages, key);
            removed_any = true;

            if delete_unused {
                self.delete_if_unused(image_id);
            }
        }
        removed_any
    }

    /// Remove pin-backed placements whose tracked content has been pruned from
    /// history, along with any relative placements orphaned by that.
    fn reap_garbage_placements(&mut self, pages: &mut PageList) {
        let keys: Vec<PlacementKey> = self
            .placements
            .iter()
            .filter_map(|(key, p)| {
                let Location::Pin(id) = p.location else {
                    return None;
                };
                pages.pin_get(id).garbage.then_some(*key)
            })
            .collect();
        if keys.is_empty() {
            return;
        }

        for key in keys {
            self.remove_placement(pages, key);
        }

        let _ = self.remove_orphans(pages, false);
        self.mark_mutated();
    }

    /// Remove every placement, releasing tracked pins.
    fn clear_placements(&mut self, pages: &mut PageList) {
        for (_, p) in self.placements.drain() {
            p.deinit(pages);
        }
    }
}

impl DeleteAction {
    /// True if this action also frees unreferenced image data.
    fn deletes_images(self) -> bool {
        match self {
            DeleteAction::All { delete }
            | DeleteAction::Id { delete, .. }
            | DeleteAction::Newest { delete, .. }
            | DeleteAction::IntersectCursor { delete }
            | DeleteAction::IntersectCell { delete, .. }
            | DeleteAction::IntersectCellZ { delete, .. }
            | DeleteAction::Range { delete, .. }
            | DeleteAction::Column { delete, .. }
            | DeleteAction::Row { delete, .. }
            | DeleteAction::Z { delete, .. } => delete,
            DeleteAction::AnimationFrames(v) => v.delete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::graphics_animation::{Animation, Frame, State};
    use crate::terminal::kitty::graphics_image::Metadata;
    use crate::terminal::pagelist::Options;

    fn new_storage() -> ImageStorage {
        ImageStorage::default()
    }

    fn new_pages(cols: CellCountInt, rows: CellCountInt) -> PageList {
        PageList::init(Options::new(cols, rows)).expect("page list")
    }

    fn new_scrollback_pages(cols: CellCountInt, rows: CellCountInt, max_size: usize) -> PageList {
        PageList::init(Options {
            cols,
            rows,
            max_size: Some(max_size),
            max_lines: None,
        })
        .expect("page list")
    }

    fn metrics(cols: CellCountInt, rows: CellCountInt) -> CellMetrics {
        CellMetrics::new(cols, rows, u32::from(cols), u32::from(rows))
    }

    fn metrics_px(
        cols: CellCountInt,
        rows: CellCountInt,
        width_px: u32,
        height_px: u32,
    ) -> CellMetrics {
        CellMetrics::new(cols, rows, width_px, height_px)
    }

    fn track(pages: &mut PageList, x: CellCountInt, y: u32) -> PinId {
        let pin = pages
            .pin(Point::Active(Coordinate::new(x, y)))
            .expect("visible pin");
        pages.track_pin(pin)
    }

    fn at(pages: &mut PageList, x: CellCountInt, y: u32) -> Placement {
        Placement {
            location: Location::Pin(track(pages, x, y)),
            ..Placement::default()
        }
    }

    fn add_at(
        s: &mut ImageStorage,
        pages: &mut PageList,
        image_id: u32,
        placement_id: u32,
        x: CellCountInt,
        y: u32,
    ) {
        let p = at(pages, x, y);
        s.add_placement(pages, image_id, placement_id, p)
            .expect("add placement");
    }

    fn key(image_id: u32, placement_id: u32) -> PlacementKey {
        PlacementKey {
            image_id,
            placement_id: PlacementId::external(placement_id),
        }
    }

    fn active_coord(pages: &PageList, id: PinId) -> Coordinate {
        pages
            .point_from_pin(Tag::Active, pages.pin_get(id))
            .expect("pin is in the active area")
            .coord()
    }

    fn image(id: u32) -> Image {
        Image {
            id,
            ..Image::default()
        }
    }

    fn sized_image(id: u32, width: u32, height: u32) -> Image {
        Image {
            id,
            width,
            height,
            ..Image::default()
        }
    }

    fn stars() -> Vec<u8> {
        vec![b'*'; 64]
    }

    fn base_cursor() -> Point {
        Point::Active(Coordinate::new(0, 0))
    }

    #[test]
    fn storage_add_placement_with_zero_placement_id() {
        let mut pages = new_pages(100, 100);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 0, 25, 25);
        add_at(&mut s, &mut pages, 1, 0, 25, 25);

        assert_eq!(2, s.placements.len());
        assert_eq!(2, s.images.len());
        assert!(s.placements.contains_key(&PlacementKey {
            image_id: 1,
            placement_id: PlacementId::internal(0),
        }));
        assert!(s.placements.contains_key(&PlacementKey {
            image_id: 1,
            placement_id: PlacementId::internal(1),
        }));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_replacing_placement_releases_tracked_pin() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();

        let tracked = pages.count_tracked_pins();
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        assert_eq!(tracked + 1, pages.count_tracked_pins());

        let replacement_pin = track(&mut pages, 2, 2);
        s.add_placement(
            &mut pages,
            1,
            1,
            Placement {
                location: Location::Pin(replacement_pin),
                ..Placement::default()
            },
        )
        .unwrap();
        assert_eq!(1, s.placements.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert_eq!(
            replacement_pin,
            s.placements[&key(1, 1)].location.unwrap_pin()
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_adding_placement_reclaims_garbage_placements() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();

        let tracked = pages.count_tracked_pins();
        let old_pin = track(&mut pages, 0, 0);
        s.add_placement(
            &mut pages,
            1,
            0,
            Placement {
                location: Location::Pin(old_pin),
                ..Placement::default()
            },
        )
        .unwrap();
        pages.pin_mut(old_pin).garbage = true;

        let new_pin = track(&mut pages, 1, 1);
        s.add_placement(
            &mut pages,
            1,
            0,
            Placement {
                location: Location::Pin(new_pin),
                ..Placement::default()
            },
        )
        .unwrap();

        assert_eq!(1, s.placements.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert_eq!(
            new_pin,
            s.placements[&PlacementKey {
                image_id: 1,
                placement_id: PlacementId::internal(1),
            }]
                .location
                .unwrap_pin()
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_placement_count_limit_permits_replacement() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        s.add_placement(&mut pages, 1, 1, Placement::default())
            .unwrap();

        s.images.get_mut(&1).unwrap().metadata.placement_count = PLACEMENT_COUNT_LIMIT;
        s.add_placement(&mut pages, 1, 1, Placement::default())
            .unwrap();
        assert_eq!(
            Err(StorageError::OutOfMemory),
            s.add_placement(&mut pages, 1, 2, Placement::default())
        );
        assert_eq!(1, s.placements.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_visible_placements_and_matching_images() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.images.len());
        assert!(s.images.contains_key(&3));
        assert_eq!(0, s.placements.len());
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_placements_and_images_preserves_limit() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.total_limit = 5000;

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.images.len());
        assert!(s.images.contains_key(&3));
        assert_eq!(0, s.placements.len());
        assert_eq!(5000, s.total_limit);
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_visible_placements_preserves_scrollback() {
        let mut pages = new_scrollback_pages(2, 2, 4096);
        let m = metrics(2, 2);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        pages.grow().unwrap();

        let history_key = key(1, 1);
        assert!(
            pages
                .point_from_pin(Tag::Active, s.placements[&history_key].pin(&pages).unwrap())
                .is_none()
        );

        add_at(&mut s, &mut pages, 1, 2, 0, 0);

        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&history_key));
        assert_eq!(1, s.images.len());
        assert!(s.images.contains_key(&1));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_includes_placements_spanning_into_active_area() {
        let mut pages = new_scrollback_pages(2, 2, 4096);
        let m = metrics(2, 2);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 1, 2)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        pages.grow().unwrap();

        let p = s.placements[&key(1, 1)];
        let pin = p.pin(&pages).unwrap();
        assert!(pages.point_from_pin(Tag::Active, pin).is_none());
        let rect = p.rect(s.image_by_id(1).unwrap(), &pages, &m).unwrap();
        assert!(
            pages
                .point_from_pin(Tag::Active, rect.bottom_right)
                .is_some()
        );

        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert_eq!(0, s.placements.len());
        assert_eq!(0, s.images.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_placements() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::All { delete: false },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(0, s.placements.len());
        assert_eq!(3, s.images.len());
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_placements_by_image_id() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: false,
                image_id: 2,
                placement_id: 0,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(3, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_all_placements_by_image_id_and_unused_images() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 2,
                placement_id: 0,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(2, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_placement_by_specific_id() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 1, 2, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 2,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(2, s.placements.len());
        assert_eq!(3, s.images.len());
        assert_eq!(tracked + 2, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_uppercase_id_delete_preserves_image_when_placement_does_not_match() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();

        let dirty = s.dirty;
        let generation = s.generation;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 7,
            },
        );

        assert!(s.image_by_id(1).is_some());
        assert_eq!(dirty, s.dirty);
        assert_eq!(generation, s.generation);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_uppercase_id_delete_frees_image_after_placement_matches() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        add_at(&mut s, &mut pages, 1, 9, 1, 1);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 9,
            },
        );

        assert_eq!(0, s.placements.len());
        assert_eq!(0, s.images.len());
        assert_ne!(dirty, s.dirty);
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_uppercase_id_delete_without_placement_frees_unplaced_image() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 0,
            },
        );

        assert_eq!(0, s.images.len());
        assert_ne!(dirty, s.dirty);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_intersecting_cursor() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 25, 25);

        let cursor = Point::Active(Coordinate::new(12, 12));
        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &m,
            cursor,
            DeleteAction::IntersectCursor { delete: false },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(2, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert!(s.placements.contains_key(&key(1, 2)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_intersecting_cursor_checks_interior_row_column() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 20, 0);

        // Inside the right placement, on a shared interior row, but outside
        // the left placement's columns.
        s.delete(
            &mut pages,
            &m,
            Point::Active(Coordinate::new(21, 5)),
            DeleteAction::IntersectCursor { delete: false },
        );

        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&key(1, 1)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_intersecting_cell_checks_interior_row_column() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 20, 0);

        // Protocol coordinates are one-based, so this targets cell (21, 5).
        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::IntersectCell {
                delete: false,
                x: 22,
                y: 6,
            },
        );

        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&key(1, 1)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_intersecting_cursor_plus_unused() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 25, 25);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &m,
            Point::Active(Coordinate::new(12, 12)),
            DeleteAction::IntersectCursor { delete: true },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(2, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert!(s.placements.contains_key(&key(1, 2)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_intersecting_cursor_hits_multiple() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 25, 25);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &m,
            Point::Active(Coordinate::new(26, 26)),
            DeleteAction::IntersectCursor { delete: true },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(0, s.placements.len());
        assert_eq!(1, s.images.len());
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_by_column() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 25, 25);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::Column {
                delete: false,
                x: 60,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(2, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert!(s.placements.contains_key(&key(1, 1)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_by_column_1x1() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 1, 0);
        add_at(&mut s, &mut pages, 1, 3, 2, 0);

        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::Column {
                delete: false,
                x: 2,
            },
        );
        assert_eq!(2, s.placements.len());
        assert_eq!(1, s.images.len());
        assert!(s.placements.contains_key(&key(1, 1)));
        assert!(s.placements.contains_key(&key(1, 3)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_by_row() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let tracked = pages.count_tracked_pins();
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 50, 50)).unwrap();
        s.add_image(&mut pages, sized_image(2, 25, 25)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 25, 25);

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::Row {
                delete: false,
                y: 60,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.placements.len());
        assert_eq!(2, s.images.len());
        assert_eq!(tracked + 1, pages.count_tracked_pins());
        assert!(s.placements.contains_key(&key(1, 1)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_by_row_1x1() {
        let mut pages = new_pages(100, 100);
        let m = metrics(100, 100);
        let mut s = new_storage();
        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        add_at(&mut s, &mut pages, 1, 2, 0, 1);
        add_at(&mut s, &mut pages, 1, 3, 0, 2);

        s.delete(
            &mut pages,
            &m,
            base_cursor(),
            DeleteAction::Row {
                delete: false,
                y: 2,
            },
        );
        assert_eq!(2, s.placements.len());
        assert_eq!(1, s.images.len());
        assert!(s.placements.contains_key(&key(1, 1)));
        assert!(s.placements.contains_key(&key(1, 3)));

        s.deinit(&mut pages);
    }

    fn range_fixture(placements: &[u32]) -> (PageList, ImageStorage) {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        for &id in placements {
            add_at(&mut s, &mut pages, id, 1, 1, 1);
        }
        (pages, s)
    }

    #[test]
    fn storage_delete_images_by_range_1() {
        let (mut pages, mut s) = range_fixture(&[1, 2]);
        let tracked = pages.count_tracked_pins() - 2;
        assert_eq!(3, s.images.len());
        assert_eq!(2, s.placements.len());

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Range {
                delete: false,
                first: 1,
                last: 2,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(3, s.images.len());
        assert_eq!(0, s.placements.len());
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_images_by_range_2() {
        let (mut pages, mut s) = range_fixture(&[1, 2]);
        let tracked = pages.count_tracked_pins() - 2;

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Range {
                delete: true,
                first: 1,
                last: 2,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(1, s.images.len());
        assert_eq!(0, s.placements.len());
        assert_eq!(tracked, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_images_by_range_3() {
        let (mut pages, mut s) = range_fixture(&[1, 2, 3]);
        let tracked = pages.count_tracked_pins() - 3;

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Range {
                delete: false,
                first: 2,
                last: 2,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(3, s.images.len());
        assert_eq!(2, s.placements.len());
        assert!(s.placements.contains_key(&key(1, 1)));
        assert!(s.placements.contains_key(&key(3, 1)));
        assert_eq!(tracked + 2, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_images_by_range_4() {
        let (mut pages, mut s) = range_fixture(&[1, 2, 3]);
        let tracked = pages.count_tracked_pins() - 3;

        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Range {
                delete: true,
                first: 2,
                last: 2,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert_eq!(2, s.images.len());
        assert_eq!(2, s.placements.len());
        assert!(s.placements.contains_key(&key(1, 1)));
        assert!(s.placements.contains_key(&key(3, 1)));
        assert_eq!(tracked + 2, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_uppercase_range_deletes_unplaced_image_data() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }

        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Range {
                delete: true,
                first: 0,
                last: 2,
            },
        );
        assert_eq!(1, s.images.len());
        assert!(s.images.contains_key(&3));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_delete_images_by_empty_range() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        for id in 1..=2 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        add_at(&mut s, &mut pages, 2, 1, 1, 1);
        let tracked = pages.count_tracked_pins() - 2;
        let m = metrics(3, 3);

        for (first, last) in [(5, 4), (5, 0), (0, 0)] {
            s.delete(
                &mut pages,
                &m,
                base_cursor(),
                DeleteAction::Range {
                    delete: true,
                    first,
                    last,
                },
            );
            assert_eq!(2, s.images.len());
            assert_eq!(2, s.placements.len());
        }

        assert_eq!(tracked + 2, pages.count_tracked_pins());
        s.deinit(&mut pages);
    }

    #[test]
    fn storage_erase_display_preserves_scrollback_and_reclaims_unplaced_images() {
        let mut pages = new_scrollback_pages(2, 2, 4096);
        let m = metrics(2, 2);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        pages.grow().unwrap();

        let history_key = key(1, 1);
        assert!(
            pages
                .point_from_pin(Tag::Active, s.placements[&history_key].pin(&pages).unwrap())
                .is_none()
        );

        s.add_image(&mut pages, sized_image(2, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 2, 1, 0, 0);
        s.add_image(&mut pages, sized_image(3, 1, 1)).unwrap();

        s.clear_screen(&mut pages, &m);
        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&history_key));
        assert_eq!(1, s.images.len());
        assert!(s.images.contains_key(&1));
        assert!(!s.images.contains_key(&2));
        assert!(!s.images.contains_key(&3));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_erase_scrollback_removes_placements_in_history() {
        let mut pages = new_scrollback_pages(2, 2, 4096);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        pages.grow().unwrap();
        s.add_image(&mut pages, sized_image(2, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 2, 1, 0, 0);

        s.erase_history(&mut pages, None);
        pages.erase_history(None);

        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&key(2, 1)));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_partial_history_erase_keeps_later_history_placements() {
        let mut pages = new_scrollback_pages(2, 2, 4096);
        let mut s = new_storage();

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        s.add_image(&mut pages, sized_image(2, 1, 1)).unwrap();
        add_at(&mut s, &mut pages, 2, 1, 0, 1);
        pages.grow().unwrap();
        pages.grow().unwrap();

        let bl = Point::History(Coordinate::new(0, 0));
        s.erase_history(&mut pages, Some(bl));
        pages.erase_history(Some(bl));

        assert_eq!(1, s.placements.len());
        let p = s.placements[&key(2, 1)].pin(&pages).unwrap();
        assert_eq!(
            Coordinate::new(0, 0),
            pages
                .point_from_pin(Tag::History, p)
                .expect("history pin")
                .coord()
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_cell_offsets_stay_within_explicit_destination_rectangle() {
        let m = metrics_px(5, 5, 50, 100);
        let placement = Placement {
            location: Location::Virtual,
            x_offset: 3,
            y_offset: 4,
            columns: 2,
            rows: 1,
            ..Placement::default()
        };
        let image = sized_image(0, 4, 3);

        assert_eq!((17, 16), placement.pixel_size(&image, &m));
        let grid = placement.grid_size(&image, &m);
        assert_eq!(2, grid.cols);
        assert_eq!(1, grid.rows);
    }

    #[test]
    fn storage_cell_offsets_clamp_to_cell_bounds() {
        let m = metrics_px(5, 5, 50, 100);
        let placement = Placement {
            location: Location::Virtual,
            x_offset: u32::MAX,
            y_offset: u32::MAX,
            columns: 1,
            rows: 1,
            ..Placement::default()
        };
        assert_eq!((9, 19), placement.cell_offset(&m));

        let image = sized_image(0, 1, 1);
        assert_eq!((1, 1), placement.pixel_size(&image, &m));
    }

    #[test]
    fn storage_aspect_ratio_calculation_when_only_columns_or_rows_specified() {
        let m = metrics_px(100, 100, 1000, 2000);

        // 10 columns * 10px = 100px wide; 100 * 9/16 = 56.25 -> 56.
        let placement = Placement {
            location: Location::Virtual,
            columns: 10,
            ..Placement::default()
        };
        assert_eq!((100, 56), placement.pixel_size(&sized_image(1, 16, 9), &m));

        // 5 rows * 20px = 100px tall; 100 * 16/9 = 177.77 -> 178.
        let placement = Placement {
            location: Location::Virtual,
            rows: 5,
            ..Placement::default()
        };
        assert_eq!((178, 100), placement.pixel_size(&sized_image(2, 16, 9), &m));
    }

    #[test]
    fn storage_default_source_rectangle_is_intersected_before_sizing() {
        let m = metrics(5, 5);
        let placement = Placement {
            location: Location::Virtual,
            source_x: 3,
            source_y: 1,
            ..Placement::default()
        };
        assert_eq!((1, 2), placement.pixel_size(&sized_image(0, 4, 3), &m));
    }

    #[test]
    fn storage_explicit_source_rectangle_is_intersected_before_sizing() {
        let m = metrics_px(10, 10, 100, 100);
        let placement = Placement {
            location: Location::Virtual,
            source_x: 8,
            source_y: 7,
            source_width: 8,
            source_height: 8,
            columns: 2,
            ..Placement::default()
        };
        assert_eq!((20, 30), placement.pixel_size(&sized_image(0, 10, 10), &m));
    }

    #[test]
    fn storage_placement_geometry_handles_untrusted_dimensions() {
        let max = u32::MAX;
        let mut m = metrics_px(2, 2, max, max);
        let image = sized_image(0, 1, 1);

        // Cell dimensions multiplied by protocol-controlled counts saturate.
        let placement = Placement {
            location: Location::Virtual,
            columns: 3,
            rows: 3,
            ..Placement::default()
        };
        assert_eq!((max, max), placement.pixel_size(&image, &m));

        let placement = Placement {
            location: Location::Virtual,
            columns: 3,
            source_height: max,
            ..Placement::default()
        };
        assert_eq!((max, max), placement.pixel_size(&image, &m));

        let placement = Placement {
            location: Location::Virtual,
            rows: 3,
            source_width: max,
            ..Placement::default()
        };
        assert_eq!((max, max), placement.pixel_size(&image, &m));

        // Pixel offsets clamp to the cell before grid geometry.
        m = metrics_px(2, 2, 2, 2);
        let placement = Placement {
            location: Location::Virtual,
            x_offset: max,
            y_offset: max,
            ..Placement::default()
        };
        let grid = placement.grid_size(&image, &m);
        assert_eq!((1, 1), (grid.cols, grid.rows));

        let mut pages = new_pages(2, 2);
        let pin = track(&mut pages, 0, 0);

        // Explicit maximum dimensions clamp the rectangle to the terminal.
        let placement = Placement {
            location: Location::Pin(pin),
            columns: max,
            rows: 1,
            ..Placement::default()
        };
        let rect = placement.rect(&image, &pages, &m).unwrap();
        assert_eq!(1, rect.bottom_right.x);

        // A garbage pin is not visible.
        pages.pin_mut(pin).garbage = true;
        let placement = Placement {
            location: Location::Pin(pin),
            columns: 1,
            rows: 1,
            ..Placement::default()
        };
        assert!(placement.rect(&image, &pages, &m).is_none());
        pages.pin_mut(pin).garbage = false;

        // No pixel geometry: an empty grid has no rectangle.
        m = metrics_px(2, 2, 0, 0);
        let placement = Placement {
            location: Location::Pin(pin),
            columns: 1,
            ..Placement::default()
        };
        let grid = placement.grid_size(&image, &m);
        assert_eq!((0, 0), (grid.cols, grid.rows));
        assert!(placement.rect(&image, &pages, &m).is_none());

        pages.untrack_pin(pin);
    }

    #[test]
    fn storage_generation_stamps_on_image_add_and_replace() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        assert_eq!(0, s.generation);

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        let gen1 = s.generation;
        assert!(gen1 > 0);
        assert_eq!(gen1, s.image_by_id(1).unwrap().generation);

        s.add_image(&mut pages, sized_image(2, 1, 1)).unwrap();
        let gen2 = s.generation;
        assert!(gen2 > gen1);
        assert_eq!(gen2, s.image_by_id(2).unwrap().generation);

        s.add_image(&mut pages, sized_image(1, 1, 1)).unwrap();
        let gen3 = s.generation;
        assert!(gen3 > gen2);
        assert_eq!(gen3, s.image_by_id(1).unwrap().generation);

        // Image 2 kept its stamp.
        assert_eq!(gen2, s.image_by_id(2).unwrap().generation);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_generation_bumps_on_placement_and_delete() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        let gen_add = s.generation;

        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        let gen_place = s.generation;
        assert!(gen_place > gen_add);

        // Reads don't change the generation.
        let _ = s.image_by_id(1);
        let _ = s.image_by_number(1);
        assert_eq!(gen_place, s.generation);

        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert!(s.generation > gen_place);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_generation_bumps_when_set_limit_evicts_or_disables() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                width: 1,
                height: 1,
                data: Data::Complete(b"1234".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();
        let gen_add = s.generation;

        let dirty_add = s.dirty;
        s.set_limit(&mut pages, 1);
        assert_ne!(dirty_add, s.dirty);
        assert!(s.generation > gen_add);
        assert_eq!(0, s.images.len());
        let gen_evict = s.generation;

        let dirty_evict = s.dirty;
        s.set_limit(&mut pages, 0);
        assert_ne!(dirty_evict, s.dirty);
        assert!(s.generation > gen_evict);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_image_by_number_returns_most_recently_transmitted() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                number: 7,
                ..Image::default()
            },
        )
        .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 2,
                number: 7,
                ..Image::default()
            },
        )
        .unwrap();
        assert_eq!(2, s.image_by_number(7).unwrap().id);

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                number: 7,
                ..Image::default()
            },
        )
        .unwrap();
        assert_eq!(1, s.image_by_number(7).unwrap().id);

        // Showing another frame doesn't make it the newest.
        s.mark_image_content_changed(2);
        assert_eq!(1, s.image_by_number(7).unwrap().id);
        assert_eq!(1, s.image_ptr_by_id_or_number(0, 7).unwrap().id);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_next_generation_is_unique_and_monotonic() {
        let a = next_generation();
        let b = next_generation();
        assert!(b > a);
        assert!(a > 0);
    }

    #[test]
    fn storage_no_op_delete_does_not_mark_a_mutation() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::All { delete: true },
        );
        assert_eq!(0, s.dirty);
        assert_eq!(0, s.generation);

        s.add_image(&mut pages, image(1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        let gen_before = s.generation;
        let dirty = s.dirty;
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: false,
                image_id: 42,
                placement_id: 0,
            },
        );
        assert_eq!(dirty, s.dirty);
        assert_eq!(gen_before, s.generation);

        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: false,
                image_id: 1,
                placement_id: 0,
            },
        );
        assert_ne!(dirty, s.dirty);
        assert!(s.generation > gen_before);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_evicts_images_in_priority_order() {
        let mut pages = new_pages(3, 3);
        let mut s = ImageStorage {
            total_limit: 192,
            ..ImageStorage::default()
        };

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                data: Data::Complete(stars()),
                metadata: Metadata {
                    transient: false,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 2,
                data: Data::Complete(stars()),
                metadata: Metadata {
                    transient: true,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 3,
                data: Data::Complete(stars()),
                metadata: Metadata {
                    transient: true,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        let gen_before = s.generation;
        let dirty = s.dirty;
        let result = s.evict_image(&mut pages, 96);
        assert_ne!(dirty, s.dirty);
        assert!(s.generation > gen_before);
        assert!(result);
        assert_eq!(1, s.images.len());
        assert!(!s.images.contains_key(&1));
        assert!(s.images.contains_key(&2));
        assert!(!s.images.contains_key(&3));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_eviction_releases_placement_pins() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = ImageStorage {
            total_limit: 128,
            ..ImageStorage::default()
        };

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                data: Data::Complete(stars()),
                ..Image::default()
            },
        )
        .unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        s.add_image(
            &mut pages,
            Image {
                id: 2,
                data: Data::Complete(stars()),
                ..Image::default()
            },
        )
        .unwrap();
        add_at(&mut s, &mut pages, 2, 1, 1, 1);
        assert_eq!(tracked + 2, pages.count_tracked_pins());

        // Showing another frame doesn't make the first newer.
        s.mark_image_content_changed(1);

        // Adding a third image evicts the oldest equally-ranked image and its
        // placement.
        s.add_image(
            &mut pages,
            Image {
                id: 3,
                data: Data::Complete(stars()),
                ..Image::default()
            },
        )
        .unwrap();
        assert!(!s.images.contains_key(&1));
        assert!(s.images.contains_key(&2));
        assert!(s.images.contains_key(&3));
        assert_eq!(1, s.placements.len());
        assert!(s.placements.contains_key(&key(2, 1)));
        assert_eq!(tracked + 1, pages.count_tracked_pins());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_pending_image_completes_once_and_preserves_age() {
        let mut pages = new_pages(3, 3);
        let mut s = ImageStorage {
            total_limit: 16,
            ..ImageStorage::default()
        };

        let pending = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 1,
                    number: 7,
                    width: 2,
                    height: 2,
                    format: Format::Rgba,
                    data: Data::Pending(16),
                    ..Image::default()
                },
            )
            .unwrap();
        assert_eq!(16, s.total_bytes);
        assert_eq!(1, s.image_by_number(7).unwrap().id);
        assert!(s.image_by_id(1).unwrap().data.is_pending());

        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        assert_eq!(1, s.placements.len());

        assert!(pending.complete(&mut s, b"short".to_vec()).is_err());

        let storage_generation = s.generation;
        let image_generation = s.image_by_id(1).unwrap().generation;
        let dirty = s.dirty;
        assert!(pending.complete(&mut s, vec![b'*'; 16]).is_ok());
        assert_ne!(dirty, s.dirty);
        assert!(s.generation > storage_generation);
        assert_eq!(image_generation, s.image_by_id(1).unwrap().generation);
        assert_eq!(16, s.total_bytes);
        assert_eq!(
            Some(&[b'*'; 16][..]),
            s.image_by_id(1).unwrap().data.bytes()
        );

        assert!(pending.complete(&mut s, vec![b'!'; 16]).is_err());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_stale_pending_completion_loses_to_delete_replacement_and_eviction() {
        let mut pages = new_pages(3, 3);
        let mut s = ImageStorage {
            total_limit: 8,
            ..ImageStorage::default()
        };

        let deleted = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 1,
                    data: Data::Pending(4),
                    ..Image::default()
                },
            )
            .unwrap();
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 0,
            },
        );
        assert!(deleted.complete(&mut s, b"gone".to_vec()).is_err());

        let replaced = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 2,
                    data: Data::Pending(4),
                    ..Image::default()
                },
            )
            .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 2,
                data: Data::Complete(b"live".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();
        assert!(replaced.complete(&mut s, b"late".to_vec()).is_err());
        assert_eq!(b"live", s.image_by_id(2).unwrap().data.bytes().unwrap());

        let evicted = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 3,
                    data: Data::Pending(4),
                    ..Image::default()
                },
            )
            .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 4,
                data: Data::Complete(b"12345678".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();
        assert!(s.image_by_id(3).is_none());
        assert!(evicted.complete(&mut s, b"late".to_vec()).is_err());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_replacement_reuses_pending_reservation_and_removes_placements() {
        let mut pages = new_pages(3, 3);
        let tracked = pages.count_tracked_pins();
        let mut s = ImageStorage {
            total_limit: 12,
            ..ImageStorage::default()
        };

        let pending = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 1,
                    width: 2,
                    height: 1,
                    format: Format::Rgba,
                    data: Data::Pending(8),
                    ..Image::default()
                },
            )
            .unwrap();
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        s.add_image(
            &mut pages,
            Image {
                id: 2,
                data: Data::Complete(b"keep".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                width: 2,
                height: 1,
                format: Format::Rgba,
                data: Data::Complete(b"12345678".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();
        assert!(s.images.contains_key(&1));
        assert!(s.images.contains_key(&2));
        assert_eq!(0, s.placements.len());
        assert_eq!(tracked, pages.count_tracked_pins());
        assert_eq!(0, s.image_by_id(1).unwrap().metadata.placement_count);
        assert_eq!(12, s.total_bytes);

        assert!(pending.complete(&mut s, b"snapshot".to_vec()).is_err());

        // Growing the replacement requires eviction, but the replacement ID is
        // excluded. The other image supplies the needed bytes.
        s.add_image(
            &mut pages,
            Image {
                id: 1,
                data: Data::Complete(b"1234567890".to_vec()),
                ..Image::default()
            },
        )
        .unwrap();
        assert!(s.images.contains_key(&1));
        assert!(!s.images.contains_key(&2));
        assert_eq!(0, s.placements.len());
        assert_eq!(10, s.total_bytes);

        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 0,
            },
        );
        assert_eq!(0, s.images.len());
        assert_eq!(0, s.placements.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_pending_completion_survives_a_change_of_displayed_frame() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        let pending = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 1,
                    width: 1,
                    height: 1,
                    format: Format::Rgba,
                    data: Data::Pending(4),
                    ..Image::default()
                },
            )
            .unwrap();

        // Showing another frame stamps a new image generation, but the image is
        // still the same transmission.
        s.mark_image_content_changed(1);
        let img = s.image_by_id(1).unwrap();
        assert_ne!(img.generation, pending.transmission);
        assert_eq!(pending.transmission, img.transmission);

        assert!(pending.complete(&mut s, b"rgba".to_vec()).is_ok());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_pending_animation_frames() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        let pending = s
            .add_pending_image(
                &mut pages,
                Image {
                    id: 1,
                    width: 1,
                    height: 1,
                    format: Format::Rgba,
                    data: Data::Pending(4),
                    ..Image::default()
                },
            )
            .unwrap();

        let mut anim = Animation {
            state: State::Running,
            current_index: 2,
            ..Animation::default()
        };
        for _ in 0..2 {
            anim.frames.push(Frame {
                data: Vec::new(),
                gap_ms: 10,
                pending_len: 4,
            });
        }
        s.reserve_animation_bytes(&mut pages, 1, anim.frame_bytes())
            .unwrap();
        s.images.get_mut(&1).unwrap().animation = Some(Box::new(anim));
        add_at(&mut s, &mut pages, 1, 1, 0, 0);
        assert_eq!(12, s.total_bytes);
        assert_eq!(12, s.image_by_id(1).unwrap().storage_size());

        // Nothing is displayable or playable until every frame arrives.
        assert!(pending.complete(&mut s, b"base".to_vec()).is_ok());
        let img = s.image_by_id(1).unwrap();
        assert!(img.render_data().is_pending());
        assert!(img.frame_data(3).is_none());
        assert!(s.animation_tick(0).is_none());

        // Wrong lengths, missing frames, and frame 1 (the image itself) are
        // refused.
        assert!(
            pending
                .complete_frame(&mut s, 2, b"short".to_vec())
                .is_err()
        );
        assert!(pending.complete_frame(&mut s, 4, b"none".to_vec()).is_err());
        assert!(pending.complete_frame(&mut s, 1, b"none".to_vec()).is_err());

        // Completing the current frame (frame 3) changes the displayed content.
        let generation = s.image_by_id(1).unwrap().generation;
        assert!(pending.complete_frame(&mut s, 3, b"two!".to_vec()).is_ok());
        let img = s.image_by_id(1).unwrap();
        assert_ne!(generation, img.generation);
        assert_eq!(b"two!", img.render_data().bytes().unwrap());
        assert!(s.animation_tick(0).is_none());

        // Deleting the pending frame releases its reservation. The remaining
        // frame can now play.
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::AnimationFrames(AnimationFrames {
                delete: false,
                image_id: 1,
                image_number: 0,
                frame: 2,
            }),
        );
        assert_eq!(8, s.total_bytes);
        assert!(s.animation_tick(0).is_some());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_pending_images_share_exact_eviction_ordering() {
        let mut pages = new_pages(3, 3);
        let mut s = ImageStorage {
            total_limit: 192,
            ..ImageStorage::default()
        };

        s.add_pending_image(
            &mut pages,
            Image {
                id: 1,
                data: Data::Pending(64),
                metadata: Metadata {
                    transient: false,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        s.add_pending_image(
            &mut pages,
            Image {
                id: 2,
                data: Data::Pending(64),
                metadata: Metadata {
                    transient: true,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        s.add_image(
            &mut pages,
            Image {
                id: 3,
                data: Data::Complete(stars()),
                metadata: Metadata {
                    transient: true,
                    ..Default::default()
                },
                ..Image::default()
            },
        )
        .unwrap();
        add_at(&mut s, &mut pages, 2, 1, 1, 1);

        // ID 3 is transient and unused, so one exact-size eviction is enough.
        assert!(s.evict_image(&mut pages, 64));
        assert!(s.images.contains_key(&1));
        assert!(s.images.contains_key(&2));
        assert!(!s.images.contains_key(&3));
        assert_eq!(128, s.total_bytes);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_next_image_id_number_matches_kitty_get_free_client_id() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        assert_eq!(1, s.next_image_id(ImageIdMode::Explicit));

        for id in 1..=3 {
            s.add_image(&mut pages, image(id)).unwrap();
        }
        assert_eq!(4, s.next_image_id(ImageIdMode::Explicit));

        // The first gap is filled, even when higher IDs exist.
        s.add_image(&mut pages, image(100)).unwrap();
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 2,
                placement_id: 0,
            },
        );
        assert_eq!(2, s.next_image_id(ImageIdMode::Explicit));

        // 1 is reused as soon as it is free.
        s.delete(
            &mut pages,
            &metrics(3, 3),
            base_cursor(),
            DeleteAction::Id {
                delete: true,
                image_id: 1,
                placement_id: 0,
            },
        );
        assert_eq!(1, s.next_image_id(ImageIdMode::Explicit));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_next_image_id_implicit_skips_in_use_ids_and_zero() {
        let mut pages = new_pages(3, 3);
        let mut s = new_storage();

        s.add_image(&mut pages, image(2_147_483_647)).unwrap();
        s.add_image(&mut pages, image(2_147_483_648)).unwrap();
        assert_eq!(2_147_483_649, s.next_image_id(ImageIdMode::Implicit));
        assert_eq!(2_147_483_650, s.next_image_id(ImageIdMode::Implicit));

        // Wrapping skips zero, which means "no ID" protocol-wide.
        s.next_image_id = u32::MAX;
        assert_eq!(u32::MAX, s.next_image_id(ImageIdMode::Implicit));
        assert_eq!(1, s.next_image_id(ImageIdMode::Implicit));

        s.deinit(&mut pages);
    }

    fn scroll_fixture(
        cols: CellCountInt,
        rows: CellCountInt,
        width_px: u32,
        height_px: u32,
    ) -> (PageList, ImageStorage, CellMetrics) {
        let pages = new_pages(cols, rows);
        let s = new_storage();
        let m = metrics_px(cols, rows, width_px, height_px);
        (pages, s, m)
    }

    #[test]
    fn storage_scroll_margins_placement_inside_region_scrolls_and_clips_at_top() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 1,
            bottom: 4,
            left: 0,
            right: 9,
        };

        // 2-row image (10x10px cells) inside the region.
        s.add_image(&mut pages, sized_image(1, 10, 20)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 2);

        // Entirely inside: moves up with the content.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::InPlace);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 1),
            active_coord(&pages, p.location.unwrap_pin())
        );

        // Would extend above the top margin: anchored at the top margin with the
        // top cell row clipped off the source.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::InPlace);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 1),
            active_coord(&pages, p.location.unwrap_pin())
        );
        assert_eq!(10, p.source_y);
        assert_eq!(10, p.source_height);

        // Fully clipped: deleted. The image itself is retained.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::InPlace);
        state.end(&mut pages);
        assert_eq!(0, s.placements.len());
        assert_eq!(1, s.images.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_placement_straddling_region_does_not_move() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 0,
            bottom: 1,
            left: 0,
            right: 9,
        };

        // 3-row image anchored at the top of a 2-row region.
        s.add_image(&mut pages, sized_image(1, 10, 30)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::WindowShift);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 0),
            active_coord(&pages, p.location.unwrap_pin())
        );
        assert_eq!(0, p.source_y);
        assert_eq!(0, p.source_height);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_placement_below_region_does_not_move() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 0,
            bottom: 3,
            left: 0,
            right: 9,
        };

        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 5);

        for _ in 0..2 {
            let mut state =
                s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::WindowShift);
            state.end(&mut pages);
        }
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 5),
            active_coord(&pages, p.location.unwrap_pin())
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_reverse_index_clips_at_bottom() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 1,
            bottom: 4,
            left: 0,
            right: 9,
        };

        // 2-row image at the bottom of the region.
        s.add_image(&mut pages, sized_image(1, 10, 20)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 3);

        // Moves down, with the bottom cell row clipped off the source.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, 1, ScrollOp::InPlace);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 4),
            active_coord(&pages, p.location.unwrap_pin())
        );
        assert_eq!(0, p.source_y);
        assert_eq!(10, p.source_height);

        // Fully clipped: deleted.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, 1, ScrollOp::InPlace);
        state.end(&mut pages);
        assert_eq!(0, s.placements.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_scaled_placement_clips_proportionally() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 1,
            bottom: 2,
            left: 0,
            right: 9,
        };

        // A 40px-tall image scaled into 2 rows, inside a 2-row region.
        s.add_image(&mut pages, sized_image(1, 10, 40)).unwrap();
        let pin = track(&mut pages, 0, 1);
        s.add_placement(
            &mut pages,
            1,
            1,
            Placement {
                location: Location::Pin(pin),
                columns: 1,
                rows: 2,
                ..Placement::default()
            },
        )
        .unwrap();

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::InPlace);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 1),
            active_coord(&pages, p.location.unwrap_pin())
        );
        assert_eq!(20, p.source_y);
        assert_eq!(20, p.source_height);
        assert_eq!(1, p.rows);
        assert_eq!(1, p.columns);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_left_right_margins_respect_columns() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 0,
            bottom: 5,
            left: 1,
            right: 7,
        };

        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 2);
        add_at(&mut s, &mut pages, 1, 2, 2, 2);

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::WindowShift);
        state.end(&mut pages);

        // Outside the margin columns: stays.
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 2),
            active_coord(&pages, p.location.unwrap_pin())
        );

        // Inside: moves up.
        let p = s.placements[&key(1, 2)];
        assert_eq!(
            Coordinate::new(2, 1),
            active_coord(&pages, p.location.unwrap_pin())
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_large_scroll_deletes_inside_placement() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 1,
            bottom: 4,
            left: 0,
            right: 9,
        };

        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 2);

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -10, ScrollOp::InPlace);
        state.end(&mut pages);
        assert_eq!(0, s.placements.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_straddling_placement_pin_inside_region_restored() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 1,
            bottom: 4,
            left: 0,
            right: 9,
        };

        // 2-row image anchored on the bottom margin row, extending below the
        // region: not entirely inside, so it must not move.
        s.add_image(&mut pages, sized_image(1, 10, 20)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 4);

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -1, ScrollOp::WindowShift);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 4),
            active_coord(&pages, p.location.unwrap_pin())
        );
        assert_eq!(0, p.source_y);
        assert_eq!(0, p.source_height);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_margins_multi_line_scroll_up_with_scrollback() {
        let (mut pages, mut s, m) = scroll_fixture(10, 6, 100, 60);
        let region = ScrollRegion {
            top: 0,
            bottom: 3,
            left: 0,
            right: 9,
        };

        // A 1-row image inside a region whose top is the screen top, so the
        // scroll pushes text into the scrollback while the image moves.
        s.add_image(&mut pages, sized_image(1, 10, 10)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 2);

        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -2, ScrollOp::WindowShift);
        state.end(&mut pages);
        let p = s.placements[&key(1, 1)];
        assert_eq!(
            Coordinate::new(0, 0),
            active_coord(&pages, p.location.unwrap_pin())
        );

        // Another two rows scrolls it out of the region: deleted.
        let mut state = s.scroll_margins_begin(&mut pages, region, &m, -2, ScrollOp::WindowShift);
        state.end(&mut pages);
        assert_eq!(0, s.placements.len());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_scroll_without_margins_moves_placement_into_scrollback() {
        let (mut pages, mut s, _) = scroll_fixture(10, 6, 100, 60);

        s.add_image(&mut pages, sized_image(1, 10, 20)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 0, 0);

        pages.grow().unwrap();
        let p = s.placements[&key(1, 1)];
        let pin = p.location.unwrap_pin();
        assert!(
            pages
                .point_from_pin(Tag::Active, pages.pin_get(pin))
                .is_none()
        );
        assert_eq!(
            Coordinate::new(0, 0),
            pages
                .point_from_pin(Tag::History, pages.pin_get(pin))
                .expect("history pin")
                .coord()
        );

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_resolve_chain_accumulates_offsets_to_the_pin_root() {
        let mut pages = new_pages(5, 5);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        add_at(&mut s, &mut pages, 1, 1, 1, 1);
        s.add_placement(
            &mut pages,
            1,
            2,
            Placement {
                location: Location::Relative(Relative {
                    parent: key(1, 1),
                    horizontal_offset: 2,
                    vertical_offset: 1,
                }),
                ..Placement::default()
            },
        )
        .unwrap();
        s.add_placement(
            &mut pages,
            1,
            3,
            Placement {
                location: Location::Relative(Relative {
                    parent: key(1, 2),
                    horizontal_offset: -1,
                    vertical_offset: 4,
                }),
                ..Placement::default()
            },
        )
        .unwrap();

        let grandchild = s.placements[&key(1, 3)];
        let Location::Relative(rel) = grandchild.location else {
            panic!("expected relative placement");
        };
        let chain = s.resolve_chain(rel).expect("resolved chain");
        assert_eq!(key(1, 1), chain.root_key);
        assert!(matches!(chain.root.location, Location::Pin(_)));
        assert_eq!(1, chain.horizontal_offset);
        assert_eq!(5, chain.vertical_offset);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_resolve_chain_finds_virtual_roots() {
        let mut pages = new_pages(5, 5);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        s.add_placement(&mut pages, 1, 1, Placement::default())
            .unwrap();
        s.add_placement(
            &mut pages,
            1,
            2,
            Placement {
                location: Location::Relative(Relative {
                    parent: key(1, 1),
                    horizontal_offset: 1,
                    vertical_offset: 0,
                }),
                ..Placement::default()
            },
        )
        .unwrap();

        let child = s.placements[&key(1, 2)];
        let Location::Relative(rel) = child.location else {
            panic!("expected relative placement");
        };
        let chain = s.resolve_chain(rel).expect("resolved chain");
        assert!(matches!(chain.root.location, Location::Virtual));
        assert_eq!(key(1, 1), chain.root_key);
        assert_eq!(1, chain.horizontal_offset);
        assert_eq!(0, chain.vertical_offset);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_eviction_removes_orphaned_relative_placements() {
        let mut pages = new_pages(5, 5);
        let mut s = new_storage();
        s.total_limit = 8;

        // Image 1 holds most of the byte budget and has a pin placement.
        s.add_image(
            &mut pages,
            Image {
                id: 1,
                width: 2,
                height: 1,
                data: Data::Complete(vec![0; 6]),
                ..Image::default()
            },
        )
        .unwrap();
        add_at(&mut s, &mut pages, 1, 1, 1, 1);

        // Image 2's placement is relative to image 1's placement.
        s.add_image(&mut pages, image(2)).unwrap();
        s.add_placement(
            &mut pages,
            2,
            1,
            Placement {
                location: Location::Relative(Relative {
                    parent: key(1, 1),
                    horizontal_offset: 0,
                    vertical_offset: 0,
                }),
                ..Placement::default()
            },
        )
        .unwrap();

        // Adding image 3 exceeds the limit and evicts image 1 (oldest),
        // removing its placement, which orphans image 2's placement.
        s.add_image(
            &mut pages,
            Image {
                id: 3,
                width: 2,
                height: 1,
                data: Data::Complete(vec![0; 6]),
                ..Image::default()
            },
        )
        .unwrap();

        assert!(s.image_by_id(1).is_none());
        assert_eq!(0, s.placements.len());
        assert!(s.image_by_id(2).is_some());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_placeholder_target_lookup() {
        let mut pages = new_pages(5, 5);
        let mut s = new_storage();
        s.add_image(&mut pages, image(1)).unwrap();
        s.add_placement(&mut pages, 1, 5, Placement::default())
            .unwrap();

        // Exact external ID match.
        let target = s.placeholder_target(1, 5).expect("target");
        assert_eq!(key(1, 5), target.key);
        assert!(matches!(target.placement.location, Location::Virtual));

        // Zero placement ID falls back to the image's virtual placement.
        assert_eq!(key(1, 5), s.placeholder_target(1, 0).expect("target").key);
        assert!(s.placeholder_target(1, 9).is_none());
        assert!(s.placeholder_target(2, 0).is_none());

        // A non-virtual placement can't be targeted by its exact ID.
        add_at(&mut s, &mut pages, 1, 7, 0, 0);
        assert!(s.placeholder_target(1, 7).is_none());

        // Multiple virtual placements: the zero-ID fallback picks the lowest
        // external ID deterministically.
        s.add_placement(&mut pages, 1, 3, Placement::default())
            .unwrap();
        assert_eq!(key(1, 3), s.placeholder_target(1, 0).expect("target").key);

        s.deinit(&mut pages);
    }

    // The upstream "scroll margins insert/delete lines do not move placements"
    // test exercises Terminal insertLines/deleteLines, which is not ported.
    // Kitty leaves placements alone for IL/DL, so there is no storage path to
    // cover here.

    fn animation_fixture(
        state: State,
        current_index: u32,
        root_gap_ms: u32,
        frame_gap_ms: u32,
    ) -> (PageList, ImageStorage) {
        let mut pages = new_pages(10, 10);
        let mut s = new_storage();

        s.add_image(
            &mut pages,
            Image {
                id: 1,
                width: 1,
                height: 1,
                format: Format::Rgba,
                data: Data::Complete(vec![255, 0, 0, 255]),
                ..Image::default()
            },
        )
        .unwrap();

        let mut anim = Animation {
            state,
            current_index,
            root_gap_ms,
            ..Animation::default()
        };
        anim.frames.push(Frame {
            data: vec![0, 0, 255, 255],
            gap_ms: frame_gap_ms,
            pending_len: 0,
        });
        s.images.get_mut(&1).unwrap().animation = Some(Box::new(anim));

        (pages, s)
    }

    fn anim(s: &ImageStorage) -> &Animation {
        s.image_by_id(1)
            .and_then(|img| img.animation.as_deref())
            .expect("animation")
    }

    #[test]
    fn storage_animation_tick_advances_and_schedules() {
        let (mut pages, mut s) = animation_fixture(State::Running, 0, 0, 40);

        // Without a placement the animation doesn't advance (our
        // approximation of Kitty's visibility gate).
        assert_eq!(None, s.animation_tick(0));
        assert_eq!(0, anim(&s).current_index);

        add_at(&mut s, &mut pages, 1, 0, 0, 0);
        let gen1 = s.image_by_id(1).unwrap().generation;
        let dirty = s.dirty;

        // First tick: the gapless root frame is due immediately and skipped to
        // frame 2, which is due again in its 40ms gap.
        assert_eq!(Some(40), s.animation_tick(0));
        assert_eq!(1, anim(&s).current_index);
        assert!(s.image_by_id(1).unwrap().generation > gen1);
        assert_ne!(dirty, s.dirty);

        // Nothing due yet: no advance, and the delay counts down.
        let gen2 = s.image_by_id(1).unwrap().generation;
        assert_eq!(Some(30), s.animation_tick(10));
        assert_eq!(gen2, s.image_by_id(1).unwrap().generation);

        // Wrapping is fine with an infinite loop budget.
        assert_eq!(Some(40), s.animation_tick(40));
        assert_eq!(1, anim(&s).current_index);
        assert_eq!(1, anim(&s).current_loop);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_animation_tick_loading_state_parks_on_last_frame() {
        let (mut pages, mut s) = animation_fixture(State::Loading, 0, 0, 40);
        add_at(&mut s, &mut pages, 1, 0, 0, 0);

        // Reach the last frame, then park: no wakeup while waiting for frames
        // and the loop counter stays untouched.
        assert_eq!(Some(40), s.animation_tick(0));
        assert_eq!(1, anim(&s).current_index);
        assert_eq!(None, s.animation_tick(100));
        assert_eq!(1, anim(&s).current_index);
        assert_eq!(0, anim(&s).current_loop);

        // A new frame arriving resumes playback. The frame command calls
        // mark_mutated, so we do the same by hand.
        s.images
            .get_mut(&1)
            .unwrap()
            .animation
            .as_mut()
            .unwrap()
            .frames
            .push(Frame {
                data: vec![0, 255, 0, 255],
                gap_ms: 25,
                pending_len: 0,
            });
        s.mark_mutated();
        assert_eq!(Some(25), s.animation_tick(150));
        assert_eq!(2, anim(&s).current_index);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_animation_tick_exhausts_loop_budget() {
        let (mut pages, mut s) = animation_fixture(State::Running, 0, 10, 40);
        s.images
            .get_mut(&1)
            .unwrap()
            .animation
            .as_mut()
            .unwrap()
            .max_loops = 1;
        add_at(&mut s, &mut pages, 1, 0, 0, 0);

        // Root shows for 10ms, frame 2 for 40ms, then the wrap exhausts the
        // budget and playback freezes on the last frame for good.
        assert_eq!(Some(10), s.animation_tick(0));
        assert_eq!(0, anim(&s).current_index);
        assert_eq!(Some(40), s.animation_tick(10));
        assert_eq!(1, anim(&s).current_index);
        assert_eq!(None, s.animation_tick(50));
        assert_eq!(1, anim(&s).current_index);
        assert_eq!(None, s.animation_tick(500));

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_animation_tick_ignores_ineligible_animations() {
        let (mut pages, mut s) = animation_fixture(State::Stopped, 0, 0, 40);
        add_at(&mut s, &mut pages, 1, 0, 0, 0);

        // Stopped (the default) never advances.
        assert_eq!(None, s.animation_tick(0));

        // An all-gapless animation can never advance either.
        {
            let anim = s.images.get_mut(&1).unwrap().animation.as_mut().unwrap();
            anim.state = State::Running;
            anim.frames[0].gap_ms = 0;
        }
        s.mark_mutated();
        assert_eq!(None, s.animation_tick(0));
        assert_eq!(0, anim(&s).current_index);

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_animation_tick_skips_the_walk_while_idle() {
        let (mut pages, mut s) = animation_fixture(State::Stopped, 0, 0, 40);
        add_at(&mut s, &mut pages, 1, 0, 0, 0);

        // Nothing can play, so the tick records the current generation.
        assert_eq!(None, s.animation_tick(0));
        assert_eq!(Some(s.generation), s.animation_idle_generation);

        // Changing the state directly, without mark_mutated, leaves the
        // generation alone. The next tick returns early and doesn't see it.
        s.images
            .get_mut(&1)
            .unwrap()
            .animation
            .as_mut()
            .unwrap()
            .state = State::Running;
        assert_eq!(None, s.animation_tick(10));
        assert_eq!(0, anim(&s).current_index);

        // Once the change is recorded, the tick looks again and plays.
        s.mark_mutated();
        assert_eq!(Some(40), s.animation_tick(20));
        assert_eq!(1, anim(&s).current_index);
        assert!(s.animation_idle_generation.is_none());

        s.deinit(&mut pages);
    }

    #[test]
    fn storage_animation_tick_reanchors_a_restarted_clock() {
        let (mut pages, mut s) = animation_fixture(State::Running, 1, 0, 40);
        add_at(&mut s, &mut pages, 1, 0, 0, 0);
        s.images
            .get_mut(&1)
            .unwrap()
            .animation
            .as_mut()
            .unwrap()
            .frame_shown_at_ms = Some(1000);

        // A timestamp in the future means the clock restarted; the animation
        // must not stall until the old timestamp comes around again.
        assert_eq!(Some(40), s.animation_tick(5));
        assert_eq!(Some(5), anim(&s).frame_shown_at_ms);

        s.deinit(&mut pages);
    }
}
