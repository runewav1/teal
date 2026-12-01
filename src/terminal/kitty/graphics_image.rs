//! Kitty graphics image loading and storage types.
//!
//! This is a port of `src/terminal/kitty/graphics_image.zig`. A
//! [`LoadingImage`] accumulates the bytes of one image transmission (which
//! may arrive in several chunks), inflates and decodes them, and then
//! produces an [`Image`] whose pixels are always fully decoded.
//!
//! # Divergences from Ghostty
//!
//! - Image bytes are owned by a [`Vec`], so dropping an [`Image`] frees them.
//!   [`Image::deinit`] mirrors the upstream API but is not required for
//!   correctness.
//! - [`Image::animation`] owns a `Box<Animation>` instead of a borrowed
//!   pointer.
//! - PNG decoding and zlib/deflate inflation use the std-only decoders in
//!   the [`inflate`] and [`png`] inline modules rather than Wuffs. A decoder
//!   installed through [`sys::set_decode_png`] still takes precedence.
//! - The canonical path of an opened file is derived from the handle on
//!   Windows and Linux. Other Unix platforms fall back to canonicalizing the
//!   supplied path, which is slightly weaker against path replacement races.
//! - `Rect::contains` takes the [`PageList`] because the Rust [`Pin`] has no
//!   `is_between` method.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::graphics_animation::Animation;
use super::graphics_command::{
    AnimationFrameLoading, Command, Compression, Display, Format, Medium, Quiet, Response,
    Transmission,
};
use super::windows;
use crate::terminal::pagelist::{PageList, Pin};
use crate::terminal::sys;

/// Maximum width or height of an image. Taken directly from Kitty.
pub const MAX_DIMENSION: u32 = 10000;

/// Maximum size in bytes, taken from Kitty.
pub const MAX_SIZE: usize = 400 * 1024 * 1024; // 400MB

/// An image loading error.
///
/// This is the Rust equivalent of `Image.Error` in Ghostty. `OutOfMemory` is
/// included here because Rust has no separate allocator error set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A frame transmission provided fewer bytes than its declared size.
    InsufficientData,
    /// The transmission is malformed or its declared size is wrong.
    InvalidData,
    /// A zlib/deflate payload could not be inflated.
    DecompressionFailed,
    /// The image has no width or height.
    DimensionsRequired,
    /// A dimension exceeds [`MAX_DIMENSION`].
    DimensionsTooLarge,
    /// A file path is too long for the platform.
    FilePathTooLong,
    /// A temporary file is outside the configured temporary directory.
    TemporaryFileNotInTempDir,
    /// A temporary file name does not contain the Kitty prefix.
    TemporaryFileNotNamedCorrectly,
    /// The image format is unknown or unsupported.
    UnsupportedFormat,
    /// The transmission medium is not enabled.
    UnsupportedMedium,
    /// The PNG color type or bit depth is unsupported.
    UnsupportedDepth,
    /// A memory allocation failed.
    OutOfMemory,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InsufficientData => "insufficient image data",
            Self::InvalidData => "invalid image data",
            Self::DecompressionFailed => "image decompression failed",
            Self::DimensionsRequired => "image dimensions required",
            Self::DimensionsTooLarge => "image dimensions too large",
            Self::FilePathTooLong => "image file path too long",
            Self::TemporaryFileNotInTempDir => "temporary file not in temporary directory",
            Self::TemporaryFileNotNamedCorrectly => "temporary file not named correctly",
            Self::UnsupportedFormat => "unsupported image format",
            Self::UnsupportedMedium => "unsupported image transmission medium",
            Self::UnsupportedDepth => "unsupported image bit depth",
            Self::OutOfMemory => "out of memory",
        };
        f.write_str(message)
    }
}

impl std::error::Error for Error {}

/// Alias for [`Error`], matching upstream's `Image.Error`.
pub type ImageError = Error;

/// A `Result` using the image [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// A byte limit equivalent to Ghostty's `LimitedAllocator`.
///
/// The Rust global allocator cannot fail gracefully, so the decoder checks
/// this limit before allocating and reports [`Error::InvalidData`] when the
/// requested bytes would exceed it, matching the way upstream maps a
/// limit-exceeded allocation to `InvalidData`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitedAllocator {
    limit: usize,
    used: usize,
    limit_exceeded: bool,
}

impl LimitedAllocator {
    /// Create a limiter with the given byte budget.
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            limit_exceeded: false,
        }
    }

    /// The byte budget.
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes allocated through this limiter so far.
    pub const fn used(&self) -> usize {
        self.used
    }

    /// True if an allocation was rejected because it exceeded the limit.
    pub const fn limit_exceeded(&self) -> bool {
        self.limit_exceeded
    }

    /// Allocate a zeroed byte vector if it fits within the limit.
    pub fn alloc_vec(&mut self, len: usize) -> Result<Vec<u8>> {
        let total = self.used.checked_add(len).ok_or(Error::InvalidData)?;
        if total > self.limit {
            self.limit_exceeded = true;
            return Err(Error::InvalidData);
        }

        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(|_| Error::OutOfMemory)?;
        data.resize(len, 0);
        self.used = total;
        Ok(data)
    }
}

/// One image's metadata plus its decoded pixel data.
///
/// Completed images are always fully decoded: zlib payloads are inflated and
/// PNGs are converted to RGBA, so `compression` is [`Compression::None`] and
/// `format` is never [`Format::Png`] on a stored image.
#[derive(Debug, Default)]
pub struct Image {
    pub id: u32,
    pub number: u32,
    pub width: u32,
    pub height: u32,
    pub format: Format,
    pub compression: Compression,
    pub data: Data,
    pub metadata: Metadata,

    /// Unique stamp assigned when the image is added to (or replaced in) an
    /// image store. Zero means it was never stored.
    pub generation: u64,

    /// Identifies the transmission that created this image. Zero means it
    /// was never stored.
    pub transmission: u64,

    /// Animation state, non-null once an animation command attaches frames.
    pub animation: Option<Box<Animation>>,
}

/// The packed metadata word carried by an [`Image`].
///
/// Upstream packs these fields into a `u32`; Rust exposes them directly. The
/// placement count is defined as a 30-bit field upstream; callers should keep
/// it below `2^30`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Metadata {
    /// The image's transient usage hint, used to prioritize eviction.
    pub transient: bool,
    /// Set when the image was loaded without an ID or number.
    pub implicit_id: bool,
    /// Number of placements referencing this image.
    pub placement_count: u32,
}

/// Image pixel data, which may still be pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Data {
    /// Owned, decoded image bytes.
    Complete(Vec<u8>),
    /// Expected decoded byte length for a payload that has not arrived.
    Pending(usize),
}

impl Default for Data {
    fn default() -> Self {
        Self::Complete(Vec::new())
    }
}

impl Data {
    /// Bytes held or reserved by this data.
    pub const fn len(&self) -> usize {
        match self {
            Self::Complete(data) => data.len(),
            Self::Pending(expected) => *expected,
        }
    }

    /// True if this data holds or reserves no bytes.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the decoded bytes when the payload is complete.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Complete(data) => Some(data),
            Self::Pending(_) => None,
        }
    }

    /// True if the payload has not arrived yet.
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    /// A borrowed view of this data.
    pub fn as_ref(&self) -> DataRef<'_> {
        match self {
            Self::Complete(data) => DataRef::Complete(data),
            Self::Pending(expected) => DataRef::Pending(*expected),
        }
    }

    /// Release the owned bytes and leave the data empty.
    pub fn deinit(&mut self) {
        *self = Self::Complete(Vec::new());
    }
}

/// A borrowed view of [`Data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataRef<'a> {
    /// Decoded bytes are available.
    Complete(&'a [u8]),
    /// The pixels have not arrived; the value is the expected length.
    Pending(usize),
}

impl DataRef<'_> {
    /// Bytes held or reserved by this view.
    pub const fn len(&self) -> usize {
        match self {
            DataRef::Complete(data) => data.len(),
            DataRef::Pending(expected) => *expected,
        }
    }

    /// True if this view holds or reserves no bytes.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the bytes when they are available.
    pub const fn bytes(&self) -> Option<&[u8]> {
        match self {
            DataRef::Complete(data) => Some(data),
            DataRef::Pending(_) => None,
        }
    }

    /// True if the payload has not arrived yet.
    pub const fn is_pending(&self) -> bool {
        matches!(self, DataRef::Pending(_))
    }
}

impl Image {
    /// Release owned pixel and animation data.
    pub fn deinit(&mut self) {
        self.data.deinit();
        self.animation = None;
    }

    /// The pixel data that should be displayed for this image.
    ///
    /// For an animated image this is the current frame. Otherwise, and for
    /// the root frame, it is the image's own data. The result is pending when
    /// the displayed pixels have not arrived yet.
    pub fn render_data(&self) -> DataRef<'_> {
        if let Some(anim) = &self.animation
            && anim.current_index > 0
            && let Some(frame) = anim.frames.get(anim.current_index as usize - 1)
        {
            if frame.is_pending() {
                return DataRef::Pending(frame.pending_len);
            }
            return DataRef::Complete(&frame.data);
        }

        self.data.as_ref()
    }

    /// The pixel data of the given 1-based animation frame number.
    ///
    /// Returns `None` if the frame does not exist or its pixels have not
    /// arrived. Frame 1 is the image's base data and always exists while that
    /// data is complete, even for images without animation state.
    pub fn frame_data(&self, number: u32) -> Option<&[u8]> {
        match number {
            0 => None,
            1 => self.data.bytes(),
            _ => {
                let anim = self.animation.as_ref()?;
                let frame = anim.frames.get(number as usize - 2)?;
                if frame.is_pending() {
                    None
                } else {
                    Some(&frame.data)
                }
            }
        }
    }

    /// Total bytes of pixel data reserved against the storage limit: the base
    /// data plus any animation frames.
    pub fn storage_size(&self) -> usize {
        let mut total = self.data.len();
        if let Some(anim) = &self.animation {
            total += anim.frame_bytes();
        }
        total
    }

    /// A copy of this image with its pixel data omitted, mostly for logging.
    ///
    /// Unlike upstream, the animation pointer is not copied (Rust would have
    /// to deep-clone it). This is only used for diagnostics.
    pub const fn without_data(&self) -> Self {
        Self {
            id: self.id,
            number: self.number,
            width: self.width,
            height: self.height,
            format: self.format,
            compression: self.compression,
            data: Data::Complete(Vec::new()),
            metadata: self.metadata,
            generation: self.generation,
            transmission: self.transmission,
            animation: None,
        }
    }
}

/// An image that is still being loaded.
///
/// The first chunk supplies the metadata and creates the value with
/// [`LoadingImage::init`]. Later chunks are added with
/// [`LoadingImage::add_data`], and [`LoadingImage::complete`] finalizes it.
#[derive(Debug)]
pub struct LoadingImage {
    /// The in-progress image metadata.
    pub image: Image,

    /// The data that is being built up.
    pub data: Vec<u8>,

    /// Set when a transmit-and-display command should display the image after
    /// it is fully loaded.
    pub display: Option<Display>,

    /// Set when this load is an animation frame transmission (`a=f`).
    pub frame: Option<FrameContext>,

    /// Quiet settings from the initial load command.
    pub quiet: Quiet,

    /// Response identifiers from the initial load command.
    pub response: Response,

    /// The temporary directory for file transmission (`None` disables it).
    pub temporary_directory: Option<Vec<u8>>,
}

/// State for an animation frame transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameContext {
    /// Frame parameters from the initial `a=f` command.
    pub cmd: AnimationFrameLoading,

    /// The target image generation when the load began.
    pub image_generation: u64,
}

/// Whether temporary-file transmission is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TemporaryFile {
    /// Temporary-file transmission is disabled.
    #[default]
    Disabled,
    /// Temporary files are accepted from the given directory.
    Enabled {
        /// The directory temporary files are expected in.
        directory: Vec<u8>,
    },
}

/// The limits of the Kitty Graphics protocol that should be allowed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Limits {
    /// Allow the `file` medium.
    pub file: bool,
    /// Temporary-file medium settings.
    pub temporary_file: TemporaryFile,
    /// Allow the `shared_memory` medium.
    pub shared_memory: bool,
}

impl Limits {
    /// Enable every filesystem medium, accepting temporary files from `path`.
    pub fn all_with_temp_dir(path: impl Into<Vec<u8>>) -> Self {
        Self {
            file: true,
            temporary_file: TemporaryFile::Enabled {
                directory: path.into(),
            },
            shared_memory: true,
        }
    }

    /// Only the direct medium is allowed.
    pub const fn direct() -> Self {
        Self {
            file: false,
            temporary_file: TemporaryFile::Disabled,
            shared_memory: false,
        }
    }
}

impl LoadingImage {
    /// Initialize a chunked image from the first image transmission.
    ///
    /// If this is a multi-chunk image, `cmd` must be the first chunk.
    pub fn init(cmd: &Command, limits: Limits) -> Result<Self> {
        // Build our initial image from the properties sent via the control.
        // These can be overwritten by the data loading process; PNG loading
        // sets the width and height from the decoded data.
        let t = cmd.transmission().ok_or(Error::InvalidData)?;

        // Validated here rather than while parsing so the response can carry
        // the image id, matching Kitty's initialize_load_data.
        if t.format_unknown {
            return Err(Error::UnsupportedFormat);
        }

        let temporary_directory = match &limits.temporary_file {
            TemporaryFile::Enabled { directory } => Some(directory.clone()),
            TemporaryFile::Disabled => None,
        };

        let mut result = Self {
            image: Image {
                id: t.image_id,
                number: t.image_number,
                width: t.width,
                height: t.height,
                compression: t.compression,
                format: t.format,
                metadata: Metadata {
                    transient: t.usage.transient(),
                    ..Metadata::default()
                },
                ..Image::default()
            },
            data: Vec::new(),
            display: cmd.display(),
            frame: None,
            quiet: cmd.quiet,
            response: Response {
                id: t.image_id,
                image_number: t.image_number,
                placement_id: t.placement_id,
                ..Response::default()
            },
            temporary_directory,
        };

        // Special case for the direct medium: add the chunk directly.
        if t.medium == Medium::Direct {
            result.add_data(&cmd.data)?;
            return Ok(result);
        }

        // Verify capabilities and limits allow this.
        //
        // The built-in PNG decoder is always available. A hook installed in
        // `sys` only overrides it, so this check is kept for parity with
        // upstream and to give future ports a single place to change.
        if t.format == Format::Png && !png_decoding_supported() {
            return Err(Error::UnsupportedMedium);
        }

        match t.medium {
            Medium::Direct => unreachable!("direct medium handled above"),
            Medium::File => {
                if !limits.file {
                    return Err(Error::UnsupportedMedium);
                }
            }
            Medium::TemporaryFile => {
                if limits.temporary_file == TemporaryFile::Disabled {
                    return Err(Error::UnsupportedMedium);
                }
            }
            Medium::SharedMemory => {
                if !limits.shared_memory {
                    return Err(Error::UnsupportedMedium);
                }
            }
        }

        // POSIX paths cannot contain internal nulls.
        #[cfg(not(windows))]
        {
            if cmd.data.contains(&0) {
                return Err(Error::InvalidData);
            }
        }

        // Depending on the medium, load the data from the path.
        match t.medium {
            Medium::Direct => unreachable!("direct medium handled above"),
            Medium::File => result.read_file(Medium::File, t, &cmd.data)?,
            Medium::TemporaryFile => result.read_file(Medium::TemporaryFile, t, &cmd.data)?,
            Medium::SharedMemory => result.read_shared_memory(t, &cmd.data)?,
        }

        Ok(result)
    }

    /// Release owned data.
    pub fn deinit(&mut self) {
        self.image.deinit();
        self.data = Vec::new();
    }

    /// Consume and release this value.
    pub fn destroy(mut self) {
        self.deinit();
    }

    /// Add a chunk of data to the image.
    pub fn add_data(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }

        let new_len = self
            .data
            .len()
            .checked_add(data.len())
            .ok_or(Error::InvalidData)?;
        if new_len > MAX_SIZE {
            return Err(Error::InvalidData);
        }

        self.data
            .try_reserve(data.len())
            .map_err(|_| Error::OutOfMemory)?;
        self.data.extend_from_slice(data);
        Ok(())
    }

    /// Complete the chunked image, returning a fully decoded image.
    pub fn complete(&mut self) -> Result<Image> {
        // Decompress the data if it is compressed.
        self.decompress()?;

        // Decode the PNG if we have to.
        if self.image.format == Format::Png {
            self.decode_png()?;
        }

        // Validate dimensions.
        if self.image.width == 0 || self.image.height == 0 {
            return Err(Error::DimensionsRequired);
        }
        if self.image.width > MAX_DIMENSION || self.image.height > MAX_DIMENSION {
            return Err(Error::DimensionsTooLarge);
        }

        // Data length must be what we expect. The dimension check above keeps
        // this multiplication far below the integer limit.
        let bpp = Transmission::format_bpp(self.image.format) as usize;
        let expected_len = self
            .image
            .width
            .checked_mul(self.image.height)
            .and_then(|pixels| usize::try_from(pixels).ok())
            .and_then(|pixels| pixels.checked_mul(bpp))
            .ok_or(Error::DimensionsTooLarge)?;
        let actual_len = self.data.len();
        if self.frame.is_some() {
            // Kitty allows animation frames to exceed their expected length
            // and truncates it.
            if actual_len < expected_len {
                return Err(Error::InsufficientData);
            }
            self.data.truncate(expected_len);
        } else if actual_len != expected_len {
            return Err(Error::InvalidData);
        }

        // Everything looks good, move the data over.
        let mut result = std::mem::take(&mut self.image);
        result.data = Data::Complete(std::mem::take(&mut self.data));
        Ok(result)
    }

    /// Inflate the data in place when it is zlib compressed.
    fn decompress(&mut self) -> Result<()> {
        match self.image.compression {
            Compression::None => Ok(()),
            Compression::ZlibDeflate => self.decompress_zlib(),
        }
    }

    fn decompress_zlib(&mut self) -> Result<()> {
        // Provide a bounded size hint based on image metadata for the initial
        // allocation.
        let size_hint = self.zlib_size_hint();
        let decompressed =
            inflate::zlib_decode(&self.data, MAX_SIZE, size_hint).map_err(|err| match err {
                inflate::Error::OutOfMemory => Error::OutOfMemory,
                inflate::Error::InvalidData | inflate::Error::TooLarge => {
                    Error::DecompressionFailed
                }
            })?;

        self.data = decompressed;

        // Note that the image is no longer compressed.
        self.image.compression = Compression::None;
        Ok(())
    }

    fn zlib_size_hint(&self) -> Option<usize> {
        if self.image.format == Format::Png
            || self.image.width == 0
            || self.image.height == 0
            || self.image.width > MAX_DIMENSION
            || self.image.height > MAX_DIMENSION
        {
            return None;
        }

        let pixels = (self.image.width as usize).checked_mul(self.image.height as usize)?;
        let bytes = pixels.checked_mul(Transmission::format_bpp(self.image.format) as usize)?;
        (bytes <= MAX_SIZE).then_some(bytes)
    }

    /// Decode the data as PNG, updating the image dimensions and format.
    fn decode_png(&mut self) -> Result<()> {
        debug_assert_eq!(self.image.format, Format::Png);

        let result = match sys::decode_png(&self.data) {
            Some(result) => result.map_err(|_| Error::InvalidData)?,
            None => png::decode(&self.data)?,
        };

        if result.data.len() > MAX_SIZE {
            return Err(Error::InvalidData);
        }

        self.data = result.data;
        self.image.width = result.width;
        self.image.height = result.height;
        self.image.format = Format::Rgba;
        Ok(())
    }

    /// Read image data from a regular or temporary file.
    fn read_file(&mut self, medium: Medium, t: Transmission, path: &[u8]) -> Result<()> {
        debug_assert!(matches!(medium, Medium::File | Medium::TemporaryFile));

        // Some Windows paths are dangerous to even open, so the raw path is
        // checked before the open. The canonical path is checked again in
        // `validated_file_path`.
        #[cfg(windows)]
        windows::check_path(path).map_err(|_| Error::InvalidData)?;

        let open_path = path_from_bytes(path).ok_or(Error::InvalidData)?;

        // Open the file right away before validation to avoid TOCTOU issues.
        let mut file = File::open(&open_path).map_err(|_| Error::InvalidData)?;

        // Derive the path from the open handle so the file we validate is the
        // exact file we read.
        let abs_path = validated_file_path(path, &file).map_err(|_| Error::InvalidData)?;

        // Temporary file logic.
        let mut delete_path = None;
        if medium == Medium::TemporaryFile {
            let directory = self
                .temporary_directory
                .as_deref()
                .ok_or(Error::InvalidData)?;
            if !is_path_in_temp_dir(directory, &abs_path) {
                return Err(Error::TemporaryFileNotInTempDir);
            }
            if !contains_bytes(&abs_path, b"tty-graphics-protocol") {
                return Err(Error::TemporaryFileNotNamedCorrectly);
            }
            delete_path = Some(path_from_bytes(&abs_path).ok_or(Error::InvalidData)?);
        }

        let data = read_file_data(&mut file, t);

        // Close the file before deleting it: Windows will not unlink an open
        // file. Upstream also deletes after an error once cleanup is armed.
        drop(file);
        if let Some(path) = delete_path {
            let _ = std::fs::remove_file(path);
        }

        self.data = data?;
        Ok(())
    }

    /// Read image data from a POSIX shared memory object.
    ///
    /// The unix implementation writes `self.data`; the non-unix stub does not,
    /// so only that configuration can take `&self`.
    #[cfg_attr(not(unix), allow(clippy::needless_pass_by_ref_mut))]
    fn read_shared_memory(&mut self, t: Transmission, path: &[u8]) -> Result<()> {
        // The Kitty protocol requires terminals to pass shared memory names
        // unmodified to shm_open, including names without a leading slash.
        if !valid_shared_memory_name(path, 255) {
            return Err(Error::InvalidData);
        }

        #[cfg(unix)]
        {
            let (mut file, stat_size) = open_shared_memory(path)?;
            let range = self.shared_memory_range(t, stat_size)?;
            let len = range.end - range.start;

            let mut data = Vec::new();
            data.try_reserve_exact(len)
                .map_err(|_| Error::OutOfMemory)?;
            data.resize(len, 0);

            file.seek(SeekFrom::Start(range.start as u64))
                .map_err(|_| Error::InvalidData)?;
            file.read_exact(&mut data).map_err(|_| Error::InvalidData)?;

            self.data = data;
            Ok(())
        }

        #[cfg(not(unix))]
        {
            // Windows and Android do not support POSIX shared memory.
            let _ = t;
            Err(Error::UnsupportedMedium)
        }
    }

    /// Returns the byte range to copy from a shared memory object.
    #[cfg_attr(not(unix), allow(dead_code))] // covered by unit tests on Windows
    fn shared_memory_range(
        &self,
        t: Transmission,
        stat_size: usize,
    ) -> Result<std::ops::Range<usize>> {
        let expected_size: Option<usize> = match self.image.format {
            // PNG dimensions come from the decoded data.
            Format::Png => None,
            Format::Gray | Format::GrayAlpha | Format::Rgb | Format::Rgba => {
                // Validate before multiplying because protocol dimensions are
                // u32 values and may otherwise overflow.
                if self.image.width > MAX_DIMENSION || self.image.height > MAX_DIMENSION {
                    return Err(Error::DimensionsTooLarge);
                }

                let bpp = Transmission::format_bpp(self.image.format) as usize;
                let size = (self.image.width as usize)
                    .checked_mul(self.image.height as usize)
                    .and_then(|pixels| pixels.checked_mul(bpp))
                    .ok_or(Error::DimensionsTooLarge)?;
                Some(size)
            }
        };

        // Get the start offset and validate it is within the statted data.
        let start = usize::try_from(t.offset).map_err(|_| Error::InvalidData)?;
        if start > stat_size {
            return Err(Error::InvalidData);
        }

        // Validate that the length is within the stat range too.
        let available = stat_size - start;
        let data_size = if t.size > 0 {
            usize::try_from(t.size).map_err(|_| Error::InvalidData)?
        } else if self.image.compression == Compression::None {
            expected_size.unwrap_or(available)
        } else {
            available
        };
        if data_size > MAX_SIZE || data_size > available {
            return Err(Error::InvalidData);
        }

        // data_size <= available guarantees this addition cannot overflow.
        Ok(start..start + data_size)
    }
}

/// The rectangle taken up by an image placement, in grid cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Top-left cell of the placement.
    pub top_left: Pin,
    /// Bottom-right cell of the placement.
    pub bottom_right: Pin,
}

impl Rect {
    /// Returns true if the grid cell is inside this rectangle.
    ///
    /// `PageList::pin_is_between` compares page order, so its interior rows
    /// intentionally do not constrain x. The column is checked independently
    /// and `pin_is_between` is used only for the row.
    pub fn contains(&self, list: &PageList, cell: Pin) -> bool {
        if cell.x < self.top_left.x || cell.x > self.bottom_right.x {
            return false;
        }

        let mut row = cell;
        row.x = self.top_left.x;
        list.pin_is_between(row, self.top_left, self.bottom_right)
    }
}

const fn png_decoding_supported() -> bool {
    true
}

fn read_file_data(file: &mut File, t: Transmission) -> Result<Vec<u8>> {
    // The file must be a regular file.
    let metadata = file.metadata().map_err(|_| Error::InvalidData)?;
    if !metadata.is_file() {
        return Err(Error::InvalidData);
    }

    if t.offset > 0 {
        file.seek(SeekFrom::Start(u64::from(t.offset)))
            .map_err(|_| Error::InvalidData)?;
    }

    if t.size > 0 {
        // `S` is the exact number of bytes to read, not a maximum.
        let size = usize::try_from(t.size).map_err(|_| Error::InvalidData)?;
        if size > MAX_SIZE {
            return Err(Error::InvalidData);
        }

        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| Error::OutOfMemory)?;
        data.resize(size, 0);
        file.read_exact(&mut data).map_err(|_| Error::InvalidData)?;
        Ok(data)
    } else {
        // Read the rest of the file, bounded by `MAX_SIZE`.
        let mut data = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = file.read(&mut buf).map_err(|_| Error::InvalidData)?;
            if n == 0 {
                break;
            }

            let new_len = data
                .len()
                .checked_add(n)
                .filter(|&len| len <= MAX_SIZE)
                .ok_or(Error::InvalidData)?;
            data.try_reserve(new_len - data.len())
                .map_err(|_| Error::OutOfMemory)?;
            data.extend_from_slice(&buf[..n]);
        }
        Ok(data)
    }
}

/// Returns whether a name can be passed to `shm_open`.
fn valid_shared_memory_name(name: &[u8], name_max: usize) -> bool {
    if name.is_empty() || name.len() > name_max {
        return false;
    }
    if name == b"/" {
        return false;
    }
    !name.contains(&0)
}

/// Directories a temporary file is always accepted from, whatever the
/// configured temporary directory is.
const fn builtin_temp_dirs() -> &'static [&'static [u8]] {
    #[cfg(target_os = "macos")]
    {
        &[b"/tmp" as &[u8], b"/dev/shm", b"/private/tmp"]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &[b"/tmp" as &[u8], b"/dev/shm"]
    }
}

/// Returns true if `c` is a path separator on this platform.
const fn is_sep(c: u8) -> bool {
    c == b'/' || (cfg!(windows) && c == b'\\')
}

/// Returns true if `path` is `dir` or is contained within it, requiring a
/// path-separator boundary so similarly prefixed directories do not match.
fn is_path_in_dir(dir: &[u8], path: &[u8]) -> bool {
    if dir.is_empty() || !path.starts_with(dir) {
        return false;
    }
    if path.len() == dir.len() || is_sep(dir[dir.len() - 1]) {
        return true;
    }
    is_sep(path[dir.len()])
}

/// Returns true if `path` appears to be in a temporary directory.
fn is_path_in_temp_dir(directory: &[u8], path: &[u8]) -> bool {
    for builtin in builtin_temp_dirs() {
        if is_path_in_dir(builtin, path) {
            return true;
        }
    }
    if is_path_in_dir(directory, path) {
        return true;
    }

    // The temporary directory is sometimes a symlink, or differs in case or
    // 8.3 short names on Windows. Resolving it covers both.
    canonical_path_bytes(directory).is_some_and(|real| is_path_in_dir(&real, path))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// A path validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathError {
    /// The path is blocked or could not be resolved.
    InvalidData,
    /// A Windows-specific path check failed.
    #[cfg_attr(not(windows), allow(dead_code))]
    Windows(windows::Error),
}

/// Returns the canonical path of an open file after applying the file
/// transmission blocklist.
fn validated_file_path(path: &[u8], file: &File) -> std::result::Result<Vec<u8>, PathError> {
    #[cfg(windows)]
    {
        let _ = path;
        let real = windows_file_real_path(file).map_err(|_| PathError::InvalidData)?;
        windows::check_canonical_path(&real).map_err(PathError::Windows)?;
        Ok(real)
    }

    #[cfg(not(windows))]
    {
        let real = canonical_open_file(path, file).ok_or(PathError::InvalidData)?;

        // Logic copied from Kitty: catch obvious bad actors.
        if real.starts_with(b"/proc/")
            || real.starts_with(b"/sys/")
            || (real.starts_with(b"/dev/") && !real.starts_with(b"/dev/shm/"))
        {
            return Err(PathError::InvalidData);
        }

        Ok(real)
    }
}

#[cfg(windows)]
fn windows_file_real_path(file: &File) -> std::io::Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut c_void,
            path: *mut u16,
            path_len: u32,
            flags: u32,
        ) -> u32;
    }

    let handle = file.as_raw_handle();
    let mut buf = vec![0u16; 260];
    loop {
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if len == 0 {
            return Err(std::io::Error::last_os_error());
        }

        let len = len as usize;
        if len < buf.len() {
            let path = String::from_utf16(&buf[..len])
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
            return Ok(strip_windows_verbatim(&path).as_bytes().to_vec());
        }

        buf.resize(len + 1, 0);
    }
}

#[cfg(windows)]
fn strip_windows_verbatim(path: &str) -> &str {
    path.strip_prefix(r"\\?\").unwrap_or(path)
}

#[cfg(target_os = "linux")]
fn canonical_open_file(_path: &[u8], file: &File) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;

    let link = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    path_to_bytes(&link)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn canonical_open_file(path: &[u8], _file: &File) -> Option<Vec<u8>> {
    canonical_path_bytes(path)
}

#[cfg(not(any(unix, windows)))]
fn canonical_open_file(path: &[u8], _file: &File) -> Option<Vec<u8>> {
    canonical_path_bytes(path)
}

fn canonical_path_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let path = path_from_bytes(bytes)?;
    let real = std::fs::canonicalize(path).ok()?;
    path_to_bytes(&real)
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    if bytes.contains(&0) {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    let path = std::str::from_utf8(bytes).ok()?;
    Some(PathBuf::from(path))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    let path = std::str::from_utf8(bytes).ok()?;
    Some(PathBuf::from(path))
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;

    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(windows)]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    let path = path.to_str()?;
    Some(strip_windows_verbatim(path).as_bytes().to_vec())
}

#[cfg(not(any(unix, windows)))]
fn path_to_bytes(path: &Path) -> Option<Vec<u8>> {
    path.to_str().map(|path| path.as_bytes().to_vec())
}

#[cfg(unix)]
unsafe extern "C" {
    fn shm_open(
        name: *const std::ffi::c_char,
        oflag: std::ffi::c_int,
        mode: std::ffi::c_uint,
    ) -> std::ffi::c_int;
    fn shm_unlink(name: *const std::ffi::c_char) -> std::ffi::c_int;
}

#[cfg(unix)]
fn open_shared_memory(name: &[u8]) -> Result<(File, usize)> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;

    let name = CString::new(name).map_err(|_| Error::InvalidData)?;

    // O_RDONLY is zero on every POSIX platform.
    let fd = unsafe { shm_open(name.as_ptr(), 0, 0) };
    if fd < 0 {
        return Err(Error::InvalidData);
    }

    // SAFETY: `shm_open` returned a valid, owned file descriptor.
    let file = unsafe { File::from_raw_fd(fd) };

    // The Kitty protocol requires unlinking whatever name the client sent.
    let _ = unsafe { shm_unlink(name.as_ptr()) };

    // The size from stat may be larger than the expected size because shared
    // memory must be a multiple of the page size.
    let stat_size = file.metadata().map_err(|_| Error::InvalidData)?.len();
    if stat_size == 0 {
        return Err(Error::InvalidData);
    }
    let stat_size = usize::try_from(stat_size).map_err(|_| Error::InvalidData)?;

    Ok((file, stat_size))
}

/// A std-only DEFLATE/zlib decoder equivalent to the Wuffs path used by
/// Ghostty for `o=z` payloads.
mod inflate {
    /// An inflation failure.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Error {
        /// The compressed stream is malformed.
        InvalidData,
        /// An allocation failed.
        OutOfMemory,
        /// The decoded data would exceed the configured limit.
        TooLarge,
    }

    type Result<T> = std::result::Result<T, Error>;

    const MAX_BITS: usize = 15;

    const LENGTH_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];

    const LENGTH_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];

    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];

    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    /// Decode a zlib-wrapped DEFLATE stream.
    pub fn zlib_decode(data: &[u8], max: usize, size_hint: Option<usize>) -> Result<Vec<u8>> {
        if data.len() < 2 {
            return Err(Error::InvalidData);
        }

        let cmf = data[0];
        let flg = data[1];

        // CM = 8 (deflate), CINFO <= 7 (window size), header checksum valid.
        if cmf & 0x0f != 8 || cmf >> 4 > 7 {
            return Err(Error::InvalidData);
        }
        if ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
            return Err(Error::InvalidData);
        }

        // A preset dictionary is not supported.
        if flg & 0x20 != 0 {
            return Err(Error::InvalidData);
        }

        let mut reader = BitReader::new(&data[2..]);
        let mut out = Vec::new();
        out.try_reserve(size_hint.unwrap_or(0).min(max))
            .map_err(|_| Error::OutOfMemory)?;

        loop {
            let final_block = reader.read_bits(1)? != 0;
            let block_type = reader.read_bits(2)?;
            match block_type {
                0 => inflate_stored(&mut reader, &mut out, max)?,
                1 => {
                    let (literal, distance) = fixed_tables()?;
                    inflate_block(&mut reader, &mut out, max, &literal, &distance)?;
                }
                2 => {
                    let (literal, distance) = dynamic_tables(&mut reader)?;
                    inflate_block(&mut reader, &mut out, max, &literal, &distance)?;
                }
                _ => return Err(Error::InvalidData),
            }

            if final_block {
                break;
            }
        }

        reader.align_to_byte();
        let expected_adler = reader.read_u32_be()?;
        if adler32(&out) != expected_adler {
            return Err(Error::InvalidData);
        }

        Ok(out)
    }

    struct BitReader<'a> {
        data: &'a [u8],
        pos: usize,
        bit_buf: u32,
        bit_count: u8,
    }

    impl<'a> BitReader<'a> {
        const fn new(data: &'a [u8]) -> Self {
            Self {
                data,
                pos: 0,
                bit_buf: 0,
                bit_count: 0,
            }
        }

        fn read_bits(&mut self, count: u8) -> Result<u32> {
            if count == 0 {
                return Ok(0);
            }

            while self.bit_count < count {
                if self.pos >= self.data.len() {
                    return Err(Error::InvalidData);
                }
                self.bit_buf |= u32::from(self.data[self.pos]) << self.bit_count;
                self.pos += 1;
                self.bit_count += 8;
            }

            let mask = (1u32 << count) - 1;
            let value = self.bit_buf & mask;
            self.bit_buf >>= count;
            self.bit_count -= count;
            Ok(value)
        }

        /// Discard bits up to the next byte boundary, returning any whole
        /// buffered bytes to the input position.
        fn align_to_byte(&mut self) {
            let discard = self.bit_count % 8;
            self.bit_buf >>= discard;
            self.bit_count -= discard;

            let bytes = usize::from(self.bit_count / 8);
            self.pos -= bytes;
            self.bit_buf = 0;
            self.bit_count = 0;
        }

        fn read_u8(&mut self) -> Result<u8> {
            debug_assert_eq!(self.bit_count, 0);
            let byte = *self.data.get(self.pos).ok_or(Error::InvalidData)?;
            self.pos += 1;
            Ok(byte)
        }

        fn read_u16_le(&mut self) -> Result<u16> {
            let lo = u16::from(self.read_u8()?);
            let hi = u16::from(self.read_u8()?);
            Ok(lo | (hi << 8))
        }

        fn read_u32_be(&mut self) -> Result<u32> {
            let mut value = 0u32;
            for _ in 0..4 {
                value = (value << 8) | u32::from(self.read_u8()?);
            }
            Ok(value)
        }

        fn remaining(&self) -> &'a [u8] {
            &self.data[self.pos..]
        }
    }

    struct Huffman {
        counts: [u16; MAX_BITS + 1],
        symbols: Vec<u16>,
    }

    impl Huffman {
        fn new(lengths: &[u8]) -> Result<Self> {
            let mut counts = [0u16; MAX_BITS + 1];
            for &length in lengths {
                let length = usize::from(length);
                if length > MAX_BITS {
                    return Err(Error::InvalidData);
                }
                counts[length] += 1;
            }

            // Reject over-subscribed code sets.
            let mut left: i32 = 1;
            for &count in counts.iter().skip(1) {
                left = (left << 1) - i32::from(count);
                if left < 0 {
                    return Err(Error::InvalidData);
                }
            }

            let mut offsets = [0u16; MAX_BITS + 1];
            let mut total = 0u16;
            for (offset, &count) in offsets.iter_mut().zip(counts.iter()).skip(1) {
                *offset = total;
                total += count;
            }

            let mut symbols = vec![0u16; usize::from(total)];
            let mut cursor = offsets;
            for (symbol, &length) in lengths.iter().enumerate() {
                let length = usize::from(length);
                if length == 0 {
                    continue;
                }
                let index = usize::from(cursor[length]);
                let slot = symbols.get_mut(index).ok_or(Error::InvalidData)?;
                *slot = symbol as u16;
                cursor[length] += 1;
            }

            Ok(Self { counts, symbols })
        }

        fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16> {
            if self.symbols.is_empty() {
                return Err(Error::InvalidData);
            }

            let mut code: i32 = 0;
            let mut first: i32 = 0;
            let mut index: i32 = 0;

            for length in 1..=MAX_BITS {
                code |= reader.read_bits(1)? as i32;
                let count = i32::from(self.counts[length]);
                if code - first < count {
                    let symbol = index + (code - first);
                    return usize::try_from(symbol)
                        .ok()
                        .and_then(|symbol| self.symbols.get(symbol).copied())
                        .ok_or(Error::InvalidData);
                }
                index += count;
                first = (first + count) << 1;
                code <<= 1;
            }

            Err(Error::InvalidData)
        }
    }

    fn fixed_tables() -> Result<(Huffman, Huffman)> {
        let mut literal_lengths = [0u8; 288];
        for length in literal_lengths.iter_mut().take(144) {
            *length = 8;
        }
        for length in literal_lengths.iter_mut().take(256).skip(144) {
            *length = 9;
        }
        for length in literal_lengths.iter_mut().take(280).skip(256) {
            *length = 7;
        }
        for length in literal_lengths.iter_mut().skip(280) {
            *length = 8;
        }

        let distance_lengths = [5u8; 32];
        Ok((
            Huffman::new(&literal_lengths)?,
            Huffman::new(&distance_lengths)?,
        ))
    }

    fn dynamic_tables(reader: &mut BitReader<'_>) -> Result<(Huffman, Huffman)> {
        let hlit = reader.read_bits(5)? as usize + 257;
        let hdist = reader.read_bits(5)? as usize + 1;
        let hclen = reader.read_bits(4)? as usize + 4;

        if hlit > 286 || hdist > 32 {
            return Err(Error::InvalidData);
        }

        const ORDER: [usize; 19] = [
            16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
        ];

        let mut code_lengths = [0u8; 19];
        for &index in ORDER.iter().take(hclen) {
            code_lengths[index] = reader.read_bits(3)? as u8;
        }

        let code_huffman = Huffman::new(&code_lengths)?;
        let total = hlit + hdist;
        let mut lengths = vec![0u8; total];
        let mut index = 0;

        while index < total {
            match code_huffman.decode(reader)? {
                symbol @ 0..=15 => {
                    lengths[index] = symbol as u8;
                    index += 1;
                }
                16 => {
                    if index == 0 {
                        return Err(Error::InvalidData);
                    }
                    let previous = lengths[index - 1];
                    let repeat = 3 + reader.read_bits(2)? as usize;
                    fill_lengths(&mut lengths, &mut index, repeat, previous)?;
                }
                17 => {
                    let repeat = 3 + reader.read_bits(3)? as usize;
                    fill_lengths(&mut lengths, &mut index, repeat, 0)?;
                }
                18 => {
                    let repeat = 11 + reader.read_bits(7)? as usize;
                    fill_lengths(&mut lengths, &mut index, repeat, 0)?;
                }
                _ => return Err(Error::InvalidData),
            }
        }

        // The end-of-block code must exist.
        if lengths.get(256).copied().unwrap_or(0) == 0 {
            return Err(Error::InvalidData);
        }

        let literal = Huffman::new(&lengths[..hlit])?;
        let distance = Huffman::new(&lengths[hlit..])?;
        Ok((literal, distance))
    }

    fn fill_lengths(lengths: &mut [u8], index: &mut usize, repeat: usize, value: u8) -> Result<()> {
        let end = index.checked_add(repeat).ok_or(Error::InvalidData)?;
        if end > lengths.len() {
            return Err(Error::InvalidData);
        }
        for length in &mut lengths[*index..end] {
            *length = value;
        }
        *index = end;
        Ok(())
    }

    fn inflate_stored(reader: &mut BitReader<'_>, out: &mut Vec<u8>, max: usize) -> Result<()> {
        reader.align_to_byte();
        let len = usize::from(reader.read_u16_le()?);
        let nlen = usize::from(reader.read_u16_le()?);
        if len != ((!nlen) & 0xffff) {
            return Err(Error::InvalidData);
        }

        let new_len = out.len().checked_add(len).ok_or(Error::TooLarge)?;
        if new_len > max {
            return Err(Error::TooLarge);
        }
        if reader.remaining().len() < len {
            return Err(Error::InvalidData);
        }

        out.try_reserve(len).map_err(|_| Error::OutOfMemory)?;
        let start = reader.pos;
        out.extend_from_slice(&reader.data[start..start + len]);
        reader.pos += len;
        Ok(())
    }

    fn inflate_block(
        reader: &mut BitReader<'_>,
        out: &mut Vec<u8>,
        max: usize,
        literal: &Huffman,
        distance: &Huffman,
    ) -> Result<()> {
        loop {
            match literal.decode(reader)? {
                symbol @ 0..=255 => push_byte(out, symbol as u8, max)?,
                256 => return Ok(()),
                symbol @ 257..=285 => {
                    let index = usize::from(symbol - 257);
                    let length = usize::from(LENGTH_BASE[index])
                        + reader.read_bits(LENGTH_EXTRA[index])? as usize;

                    let distance_code = distance.decode(reader)?;
                    if distance_code >= 30 {
                        return Err(Error::InvalidData);
                    }
                    let distance_code = usize::from(distance_code);
                    let distance = usize::from(DIST_BASE[distance_code])
                        + reader.read_bits(DIST_EXTRA[distance_code])? as usize;

                    copy_match(out, distance, length, max)?;
                }
                _ => return Err(Error::InvalidData),
            }
        }
    }

    fn push_byte(out: &mut Vec<u8>, byte: u8, max: usize) -> Result<()> {
        if out.len() >= max {
            return Err(Error::TooLarge);
        }

        if out.len() == out.capacity() {
            let grow = out.capacity().max(4096).min(max - out.len());
            out.try_reserve(grow).map_err(|_| Error::OutOfMemory)?;
        }

        out.push(byte);
        Ok(())
    }

    fn copy_match(out: &mut Vec<u8>, distance: usize, length: usize, max: usize) -> Result<()> {
        if distance == 0 || distance > out.len() {
            return Err(Error::InvalidData);
        }

        let new_len = out.len().checked_add(length).ok_or(Error::TooLarge)?;
        if new_len > max {
            return Err(Error::TooLarge);
        }

        out.try_reserve(length).map_err(|_| Error::OutOfMemory)?;

        let start = out.len() - distance;
        for offset in 0..length {
            let byte = out[start + offset];
            out.push(byte);
        }
        Ok(())
    }

    fn adler32(data: &[u8]) -> u32 {
        const MOD: u32 = 65521;

        let mut a = 1u32;
        let mut b = 0u32;
        for &byte in data {
            a = (a + u32::from(byte)) % MOD;
            b = (b + a) % MOD;
        }
        (b << 16) | a
    }
}

/// A std-only PNG decoder equivalent to `sys.decode_png` + Wuffs.
mod png {
    use super::{Error, LimitedAllocator, MAX_SIZE, sys};

    type Result<T> = std::result::Result<T, Error>;

    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    /// Decode a non-interlaced PNG to RGBA.
    pub(super) fn decode(data: &[u8]) -> Result<sys::Image> {
        if data.get(..SIGNATURE.len()) != Some(&SIGNATURE) {
            return Err(Error::InvalidData);
        }

        let mut header: Option<Header> = None;
        let mut palette = Vec::new();
        let mut palette_alpha = Vec::new();
        let mut transparent_gray: Option<u16> = None;
        let mut transparent_rgb: Option<[u16; 3]> = None;
        let mut idat = Vec::new();
        let mut seen_iend = false;

        let mut pos = SIGNATURE.len();
        while pos < data.len() {
            let chunk_len = read_u32(data, pos)? as usize;
            if chunk_len > MAX_SIZE {
                return Err(Error::InvalidData);
            }

            let end = pos
                .checked_add(12)
                .and_then(|value| value.checked_add(chunk_len))
                .ok_or(Error::InvalidData)?;
            if end > data.len() {
                return Err(Error::InvalidData);
            }

            let chunk_type = &data[pos + 4..pos + 8];
            let chunk_data = &data[pos + 8..pos + 8 + chunk_len];
            let expected_crc = read_u32(data, pos + 8 + chunk_len)?;
            if crc32(&data[pos + 4..pos + 8 + chunk_len]) != expected_crc {
                return Err(Error::InvalidData);
            }

            match chunk_type {
                b"IHDR" => {
                    if header.is_some() || chunk_len != 13 {
                        return Err(Error::InvalidData);
                    }

                    let width = read_u32(chunk_data, 0)?;
                    let height = read_u32(chunk_data, 4)?;
                    let bit_depth = chunk_data[8];
                    let color_type = chunk_data[9];
                    if chunk_data[10] != 0 || chunk_data[11] != 0 || chunk_data[12] != 0 {
                        return Err(Error::InvalidData);
                    }
                    if width == 0 || height == 0 {
                        return Err(Error::InvalidData);
                    }
                    validate_format(color_type, bit_depth)?;

                    header = Some(Header {
                        width,
                        height,
                        bit_depth,
                        color_type,
                    });
                }
                b"PLTE" => {
                    if !chunk_len.is_multiple_of(3) || chunk_len > 256 * 3 {
                        return Err(Error::InvalidData);
                    }
                    palette = chunk_data.to_vec();
                }
                b"tRNS" => match header.as_ref().map(|header| header.color_type) {
                    Some(3) => {
                        if chunk_len > 256 {
                            return Err(Error::InvalidData);
                        }
                        palette_alpha = chunk_data.to_vec();
                    }
                    Some(0) => {
                        if chunk_len != 2 {
                            return Err(Error::InvalidData);
                        }
                        transparent_gray = Some(u16::from_be_bytes([chunk_data[0], chunk_data[1]]));
                    }
                    Some(2) => {
                        if chunk_len != 6 {
                            return Err(Error::InvalidData);
                        }
                        transparent_rgb = Some([
                            u16::from_be_bytes([chunk_data[0], chunk_data[1]]),
                            u16::from_be_bytes([chunk_data[2], chunk_data[3]]),
                            u16::from_be_bytes([chunk_data[4], chunk_data[5]]),
                        ]);
                    }
                    _ => {}
                },
                b"IDAT" => {
                    let new_len = idat
                        .len()
                        .checked_add(chunk_len)
                        .filter(|&len| len <= MAX_SIZE)
                        .ok_or(Error::InvalidData)?;
                    idat.try_reserve(new_len - idat.len())
                        .map_err(|_| Error::OutOfMemory)?;
                    idat.extend_from_slice(chunk_data);
                }
                b"IEND" => {
                    if chunk_len != 0 {
                        return Err(Error::InvalidData);
                    }
                    seen_iend = true;
                    break;
                }
                _ => {
                    // Unknown critical chunks must not be ignored.
                    if chunk_type[0].is_ascii_uppercase() {
                        return Err(Error::InvalidData);
                    }
                }
            }

            pos = end;
        }

        let header = header.ok_or(Error::InvalidData)?;
        if !seen_iend || idat.is_empty() {
            return Err(Error::InvalidData);
        }
        if header.color_type == 3 && palette.is_empty() {
            return Err(Error::InvalidData);
        }

        let channels = channels(header.color_type);
        let bits_per_pixel = usize::from(channels) * usize::from(header.bit_depth);
        let width = usize::try_from(header.width).map_err(|_| Error::InvalidData)?;
        let row_bytes = width
            .checked_mul(bits_per_pixel)
            .ok_or(Error::InvalidData)?
            .div_ceil(8);
        let height = usize::try_from(header.height).map_err(|_| Error::InvalidData)?;
        let filtered_len = row_bytes
            .checked_add(1)
            .and_then(|stride| stride.checked_mul(height))
            .ok_or(Error::InvalidData)?;
        let rgba_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(Error::InvalidData)?;

        // Keep the decoder memory-bounded by the same byte limit as the
        // loader. The filtered buffer and the RGBA result are each bounded by
        // MAX_SIZE; because they coexist, peak allocation is bounded by
        // 2 * MAX_SIZE (plus the compressed input).
        if filtered_len > MAX_SIZE || rgba_len > MAX_SIZE {
            return Err(Error::InvalidData);
        }

        let mut filtered = super::inflate::zlib_decode(&idat, MAX_SIZE, Some(filtered_len))
            .map_err(|err| match err {
                super::inflate::Error::OutOfMemory => Error::OutOfMemory,
                super::inflate::Error::InvalidData | super::inflate::Error::TooLarge => {
                    Error::InvalidData
                }
            })?;
        drop(idat);
        if filtered.len() != filtered_len {
            return Err(Error::InvalidData);
        }

        unfilter(&mut filtered, row_bytes, height, bits_per_pixel)?;

        let mut limited = LimitedAllocator::new(MAX_SIZE);
        let mut rgba = limited.alloc_vec(rgba_len)?;
        let stride = row_bytes + 1;
        let row_out = width * 4;
        for y in 0..height {
            let row = &filtered[y * stride + 1..y * stride + 1 + row_bytes];
            let out_start = y * row_out;
            convert_row(
                row,
                &mut rgba[out_start..out_start + row_out],
                &header,
                &palette,
                &palette_alpha,
                transparent_gray,
                transparent_rgb,
            )?;
        }

        Ok(sys::Image {
            width: header.width,
            height: header.height,
            data: rgba,
        })
    }

    #[derive(Debug, Clone, Copy)]
    struct Header {
        width: u32,
        height: u32,
        bit_depth: u8,
        color_type: u8,
    }

    fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
        let bytes = data.get(offset..offset + 4).ok_or(Error::InvalidData)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    const fn validate_format(color_type: u8, bit_depth: u8) -> Result<()> {
        let valid = match color_type {
            0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
            2 => matches!(bit_depth, 8 | 16),
            3 => matches!(bit_depth, 1 | 2 | 4 | 8),
            4 => matches!(bit_depth, 8 | 16),
            6 => matches!(bit_depth, 8 | 16),
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidData)
        }
    }

    const fn channels(color_type: u8) -> u8 {
        match color_type {
            0 | 3 => 1,
            2 => 3,
            4 => 2,
            _ => 4,
        }
    }

    fn unfilter(
        data: &mut [u8],
        row_bytes: usize,
        height: usize,
        bits_per_pixel: usize,
    ) -> Result<()> {
        let stride = row_bytes + 1;
        if data.len() != stride * height {
            return Err(Error::InvalidData);
        }

        let filter_bpp = bits_per_pixel.div_ceil(8).max(1);
        for y in 0..height {
            let row_start = y * stride;
            let filter = data[row_start];
            let raw_start = row_start + 1;

            for i in 0..row_bytes {
                let value = data[raw_start + i];
                let left = if i >= filter_bpp {
                    data[raw_start + i - filter_bpp]
                } else {
                    0
                };
                let up = if y > 0 {
                    data[row_start - stride + 1 + i]
                } else {
                    0
                };
                let up_left = if y > 0 && i >= filter_bpp {
                    data[row_start - stride + 1 + i - filter_bpp]
                } else {
                    0
                };

                let decoded = match filter {
                    0 => value,
                    1 => value.wrapping_add(left),
                    2 => value.wrapping_add(up),
                    3 => value.wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                    4 => value.wrapping_add(paeth(left, up, up_left)),
                    _ => return Err(Error::InvalidData),
                };
                data[raw_start + i] = decoded;
            }
        }

        Ok(())
    }

    fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
        let p = i16::from(left) + i16::from(up) - i16::from(up_left);
        let pa = (p - i16::from(left)).abs();
        let pb = (p - i16::from(up)).abs();
        let pc = (p - i16::from(up_left)).abs();

        if pa <= pb && pa <= pc {
            left
        } else if pb <= pc {
            up
        } else {
            up_left
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_row(
        row: &[u8],
        out: &mut [u8],
        header: &Header,
        palette: &[u8],
        palette_alpha: &[u8],
        transparent_gray: Option<u16>,
        transparent_rgb: Option<[u16; 3]>,
    ) -> Result<()> {
        let width = usize::try_from(header.width).map_err(|_| Error::InvalidData)?;
        if out.len() != width * 4 {
            return Err(Error::InvalidData);
        }

        match header.color_type {
            0 => {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let sample = sample(row, x, header.bit_depth, 1, 0)?;
                    let gray = scale_sample(sample, header.bit_depth);
                    let alpha = if transparent_gray == Some(sample) {
                        0
                    } else {
                        255
                    };
                    pixel.copy_from_slice(&[gray, gray, gray, alpha]);
                }
            }
            2 => {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let r = sample(row, x, header.bit_depth, 3, 0)?;
                    let g = sample(row, x, header.bit_depth, 3, 1)?;
                    let b = sample(row, x, header.bit_depth, 3, 2)?;
                    let alpha = if transparent_rgb == Some([r, g, b]) {
                        0
                    } else {
                        255
                    };
                    pixel.copy_from_slice(&[
                        scale_sample(r, header.bit_depth),
                        scale_sample(g, header.bit_depth),
                        scale_sample(b, header.bit_depth),
                        alpha,
                    ]);
                }
            }
            3 => {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let index = sample(row, x, header.bit_depth, 1, 0)? as usize;
                    let palette_index = index * 3;
                    let rgb = palette
                        .get(palette_index..palette_index + 3)
                        .ok_or(Error::InvalidData)?;
                    let alpha = palette_alpha.get(index).copied().unwrap_or(255);
                    pixel.copy_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
                }
            }
            4 => {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let gray = sample(row, x, header.bit_depth, 2, 0)?;
                    let alpha = sample(row, x, header.bit_depth, 2, 1)?;
                    let gray = scale_sample(gray, header.bit_depth);
                    pixel.copy_from_slice(&[
                        gray,
                        gray,
                        gray,
                        scale_sample(alpha, header.bit_depth),
                    ]);
                }
            }
            6 => {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let r = sample(row, x, header.bit_depth, 4, 0)?;
                    let g = sample(row, x, header.bit_depth, 4, 1)?;
                    let b = sample(row, x, header.bit_depth, 4, 2)?;
                    let a = sample(row, x, header.bit_depth, 4, 3)?;
                    pixel.copy_from_slice(&[
                        scale_sample(r, header.bit_depth),
                        scale_sample(g, header.bit_depth),
                        scale_sample(b, header.bit_depth),
                        scale_sample(a, header.bit_depth),
                    ]);
                }
            }
            _ => return Err(Error::InvalidData),
        }

        Ok(())
    }

    /// Extract one channel of pixel `x`.
    fn sample(row: &[u8], x: usize, bit_depth: u8, channels: usize, channel: usize) -> Result<u16> {
        match bit_depth {
            16 => {
                let index = x
                    .checked_mul(channels)
                    .and_then(|pixel| pixel.checked_add(channel))
                    .and_then(|sample| sample.checked_mul(2))
                    .ok_or(Error::InvalidData)?;
                let bytes = row.get(index..index + 2).ok_or(Error::InvalidData)?;
                Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
            }
            8 => {
                let index = x
                    .checked_mul(channels)
                    .and_then(|pixel| pixel.checked_add(channel))
                    .ok_or(Error::InvalidData)?;
                row.get(index)
                    .copied()
                    .map(u16::from)
                    .ok_or(Error::InvalidData)
            }
            depth => {
                let depth = usize::from(depth);
                if !matches!(depth, 1 | 2 | 4) || channel != 0 {
                    return Err(Error::InvalidData);
                }
                let bit_index = x.checked_mul(depth).ok_or(Error::InvalidData)?;
                let byte = row.get(bit_index / 8).copied().ok_or(Error::InvalidData)?;
                let shift = 8 - depth - (bit_index % 8);
                let mask = (1u8 << depth) - 1;
                Ok(u16::from((byte >> shift) & mask))
            }
        }
    }

    fn scale_sample(sample: u16, bit_depth: u8) -> u8 {
        match bit_depth {
            8 => sample as u8,
            16 => (sample >> 8) as u8,
            depth => {
                let max = (1u16 << depth) - 1;
                ((u32::from(sample) * 255) / u32::from(max)) as u8
            }
        }
    }

    pub(super) fn crc32(data: &[u8]) -> u32 {
        const TABLE: [u32; 256] = build_crc_table();

        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            let index = ((crc ^ u32::from(byte)) & 0xff) as usize;
            crc = TABLE[index] ^ (crc >> 8);
        }
        crc ^ 0xffff_ffff
    }

    const fn build_crc_table() -> [u32; 256] {
        let mut table = [0u32; 256];
        let mut n = 0;
        while n < 256 {
            let mut c = n as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[n] = c;
            n += 1;
        }
        table
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::graphics_command::Control;
    use std::sync::atomic::{AtomicU64, Ordering};

    // Upstream tests that are intentionally not ported:
    //
    // - "image load accepts shared memory names without a leading slash"
    //   needs to create a POSIX shared memory object through libc, which this
    //   std-only port does not expose.
    // - "image load: temporary file in /tmp on macOS" is macOS-only path
    //   behavior; the macOS case is covered by the real-path fallback in
    //   `is_path_in_temp_dir` but cannot be exercised on this host.
    // - "image load: png rejects oversized decoder allocation" relies on
    //   Zig's `FailingAllocator` and a decoder hook that takes an allocator.
    //   Rust's `Vec` API cannot simulate that failure path; the memory limit
    //   itself is covered by the oversized-image test below.

    fn command(transmission: Transmission, data: &[u8]) -> Command {
        Command {
            control: Control::Transmit(transmission),
            quiet: Quiet::No,
            data: data.to_vec(),
        }
    }

    #[test]
    fn temporary_file_path_must_be_inside_directory() {
        assert!(is_path_in_dir(
            b"/tmp",
            b"/tmp/tty-graphics-protocol-image.data"
        ));
        assert!(is_path_in_dir(
            b"/tmp/",
            b"/tmp/tty-graphics-protocol-image.data"
        ));
        assert!(is_path_in_dir(b"/tmp", b"/tmp"));

        assert!(!is_path_in_dir(
            b"",
            b"/tmp/tty-graphics-protocol-image.data"
        ));
        assert!(!is_path_in_dir(
            b"/tmp",
            b"/tmpX/tty-graphics-protocol-image.data"
        ));
        assert!(!is_path_in_dir(
            b"/dev/shm",
            b"/dev/shm-evil/tty-graphics-protocol-image.data"
        ));
        assert!(!is_path_in_dir(
            b"/custom/tmp",
            b"/custom/tmp-suffix/tty-graphics-protocol-image.data"
        ));
    }

    #[test]
    fn shared_memory_names() {
        assert!(valid_shared_memory_name(b"/kitty", 8));
        assert!(valid_shared_memory_name(b"/1234567", 8));
        assert!(valid_shared_memory_name(b"kitty", 8));
        assert!(valid_shared_memory_name(b"TEAMID.group/kitty", 31));
        assert!(valid_shared_memory_name(b"/kitty/image", 16));

        assert!(!valid_shared_memory_name(b"", 8));
        assert!(!valid_shared_memory_name(b"/", 8));
        assert!(!valid_shared_memory_name(b"/kitty\0image", 16));
        assert!(!valid_shared_memory_name(b"kitty\0image", 16));
        assert!(!valid_shared_memory_name(b"/12345678", 8));
    }

    #[cfg(unix)]
    #[test]
    fn image_load_rejects_shared_memory_names_containing_nul() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::SharedMemory,
                width: 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            },
            b"/kitty\0image",
        );

        assert_eq!(
            Err(Error::InvalidData),
            LoadingImage::init(
                &cmd,
                Limits {
                    file: false,
                    temporary_file: TemporaryFile::Disabled,
                    shared_memory: true,
                }
            )
            .map(|_| ())
        );
    }

    #[test]
    fn shared_memory_range_with_offset_and_size() {
        let loading = LoadingImage {
            image: Image {
                width: 1,
                height: 1,
                format: Format::Rgb,
                ..Image::default()
            },
            data: Vec::new(),
            display: None,
            frame: None,
            quiet: Quiet::No,
            response: Response::default(),
            temporary_directory: None,
        };

        let explicit = loading
            .shared_memory_range(
                Transmission {
                    offset: 2,
                    size: 3,
                    ..Transmission::default()
                },
                5,
            )
            .unwrap();
        assert_eq!(2, explicit.start);
        assert_eq!(5, explicit.end);

        let implicit = loading
            .shared_memory_range(
                Transmission {
                    offset: 2,
                    ..Transmission::default()
                },
                5,
            )
            .unwrap();
        assert_eq!(2, implicit.start);
        assert_eq!(5, implicit.end);
    }

    #[test]
    fn shared_memory_range_rejects_out_of_bounds_offset() {
        let loading = LoadingImage {
            image: Image {
                width: 1,
                height: 1,
                format: Format::Rgb,
                ..Image::default()
            },
            data: Vec::new(),
            display: None,
            frame: None,
            quiet: Quiet::No,
            response: Response::default(),
            temporary_directory: None,
        };

        assert_eq!(
            Err(Error::InvalidData),
            loading.shared_memory_range(
                Transmission {
                    offset: 4,
                    ..Transmission::default()
                },
                3
            )
        );
    }

    #[test]
    fn shared_memory_range_validates_dimensions_before_multiplication() {
        let loading = LoadingImage {
            image: Image {
                width: u32::MAX,
                height: u32::MAX,
                format: Format::Rgba,
                ..Image::default()
            },
            data: Vec::new(),
            display: None,
            frame: None,
            quiet: Quiet::No,
            response: Response::default(),
            temporary_directory: None,
        };

        assert_eq!(
            Err(Error::DimensionsTooLarge),
            loading.shared_memory_range(Transmission::default(), 1)
        );
    }

    // This specifically tests we ALLOW invalid RGB data because Kitty
    // documents that this should work.
    #[test]
    fn image_load_with_invalid_rgb_data() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                width: 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            },
            b"AAAA",
        );

        let loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        loading.destroy();
    }

    #[test]
    fn image_load_with_image_too_wide() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                width: MAX_DIMENSION + 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            },
            b"AAAA",
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        assert_eq!(
            Err(Error::DimensionsTooLarge),
            loading.complete().map(|_| ())
        );
    }

    #[test]
    fn image_load_with_image_too_tall() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                height: MAX_DIMENSION + 1,
                width: 1,
                image_id: 31,
                ..Transmission::default()
            },
            b"AAAA",
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        assert_eq!(
            Err(Error::DimensionsTooLarge),
            loading.complete().map(|_| ())
        );
    }

    #[test]
    fn image_load_rgb_zlib_compressed_direct() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::Direct,
                compression: Compression::ZlibDeflate,
                height: 96,
                width: 128,
                image_id: 31,
                ..Transmission::default()
            },
            include_bytes!("testdata/image-rgb-zlib_deflate-128x96-2147483647-raw.data"),
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
    }

    #[test]
    fn image_load_rgb_not_compressed_direct() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::Direct,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
    }

    #[test]
    fn image_load_rgb_zlib_compressed_direct_chunked() {
        let data = include_bytes!("testdata/image-rgb-zlib_deflate-128x96-2147483647-raw.data");

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::Direct,
                compression: Compression::ZlibDeflate,
                height: 96,
                width: 128,
                image_id: 31,
                more_chunks: true,
                ..Transmission::default()
            },
            &data[..1024],
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        for chunk in data[1024..].chunks(1024) {
            loading.add_data(chunk).unwrap();
        }

        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
    }

    #[test]
    fn image_load_rgb_zlib_compressed_direct_chunked_with_zero_initial_chunk() {
        let data = include_bytes!("testdata/image-rgb-zlib_deflate-128x96-2147483647-raw.data");

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::Direct,
                compression: Compression::ZlibDeflate,
                height: 96,
                width: 128,
                image_id: 31,
                more_chunks: true,
                ..Transmission::default()
            },
            b"",
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        for chunk in data.chunks(1024) {
            loading.add_data(chunk).unwrap();
        }

        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
    }

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(unique_name("mina-graphics-image-test"));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn new_in_current_dir() -> Self {
            let path = std::env::current_dir()
                .unwrap()
                .join(unique_name("mina-graphics-image-test"));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }

        fn write(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn unique_name(prefix: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        format!(
            "{prefix}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[cfg(unix)]
    fn path_bytes(path: &Path) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;

        path.as_os_str().as_bytes().to_vec()
    }

    #[cfg(windows)]
    fn path_bytes(path: &Path) -> Vec<u8> {
        path.to_string_lossy().as_bytes().to_vec()
    }

    #[cfg(windows)]
    fn real_path(path: &Path) -> PathBuf {
        let path = std::fs::canonicalize(path).unwrap();
        let text = path.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    }

    #[cfg(not(windows))]
    fn real_path(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn image_load_temporary_file_without_correct_path() {
        let dir = TestDir::new();
        let path = dir.write(
            "image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        assert_eq!(
            Err(Error::TemporaryFileNotNamedCorrectly),
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(path_bytes(dir.path()))).map(|_| ())
        );

        // Temporary file should still be there.
        assert!(path.exists());
    }

    #[test]
    fn image_load_temporary_file_outside_directory_prefix_is_rejected() {
        let dir = TestDir::new();
        let trusted = dir.join("temp");
        let outside = dir.join("temp-suffix");
        std::fs::create_dir_all(&trusted).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let filename = "tty-graphics-protocol-image.data";
        let outside_path = outside.join(filename);
        std::fs::write(
            &outside_path,
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        )
        .unwrap();

        // A file in a built-in temporary directory is accepted whatever the
        // configured directory is, so skip when the test directory is under
        // one (as some package builds do).
        let outside_real = real_path(&outside_path);
        let outside_bytes = path_bytes(&outside_real);
        for builtin in builtin_temp_dirs() {
            if is_path_in_dir(builtin, &outside_bytes) {
                return;
            }
        }

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &outside_bytes,
        );

        assert_eq!(
            Err(Error::TemporaryFileNotInTempDir),
            LoadingImage::init(
                &cmd,
                Limits::all_with_temp_dir(path_bytes(&real_path(&trusted)))
            )
            .map(|_| ())
        );

        // Rejection must happen before temporary-file cleanup is armed.
        assert!(outside_path.exists());
    }

    #[test]
    fn image_load_rgb_not_compressed_temporary_file() {
        let dir = TestDir::new();
        let path = dir.write(
            "tty-graphics-protocol-image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        let mut loading =
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(path_bytes(dir.path()))).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);

        // Temporary file should be gone.
        assert!(!path.exists());
    }

    #[test]
    fn image_load_rgb_not_compressed_regular_file() {
        let dir = TestDir::new();
        let path = dir.write(
            "image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        let mut loading =
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(path_bytes(dir.path()))).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
        assert!(path.exists());
    }

    #[test]
    fn image_load_regular_file_size_reads_exactly_requested_bytes() {
        let dir = TestDir::new();
        let path = dir.write("image.data", &[1, 2, 3, 4, 5, 6]);

        for (offset, expected) in [(0u32, [1u8, 2, 3]), (3, [4, 5, 6])] {
            let cmd = command(
                Transmission {
                    format: Format::Rgb,
                    medium: Medium::File,
                    width: 1,
                    height: 1,
                    size: 3,
                    offset,
                    image_id: 31,
                    ..Transmission::default()
                },
                &path_bytes(&path),
            );

            let mut loading = LoadingImage::init(
                &cmd,
                Limits {
                    file: true,
                    temporary_file: TemporaryFile::Disabled,
                    shared_memory: false,
                },
            )
            .unwrap();
            let image = loading.complete().unwrap();

            assert_eq!(Some(&expected[..]), image.data.bytes());
        }
    }

    #[test]
    fn image_load_regular_file_size_rejects_short_data() {
        let dir = TestDir::new();
        let path = dir.write("image.data", &[1, 2]);

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                width: 1,
                height: 1,
                size: 3,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        assert_eq!(
            Err(Error::InvalidData),
            LoadingImage::init(
                &cmd,
                Limits {
                    file: true,
                    temporary_file: TemporaryFile::Disabled,
                    shared_memory: false,
                }
            )
            .map(|_| ())
        );
    }

    #[test]
    fn image_load_rgb_not_compressed_relative_regular_file() {
        let dir = TestDir::new_in_current_dir();
        let path = dir.write(
            "image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let relative = path
            .strip_prefix(std::env::current_dir().unwrap())
            .unwrap()
            .to_path_buf();

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&relative),
        );

        let mut loading = LoadingImage::init(
            &cmd,
            Limits {
                file: true,
                temporary_file: TemporaryFile::Disabled,
                shared_memory: false,
            },
        )
        .unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
    }

    // Upstream runs this on every non-Windows target. This port derives the
    // handle path from /proc on Linux only; other Unix targets fall back to
    // path canonicalization, so the race test is limited to Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn image_load_blocklist_applies_to_opened_file_after_symlink_swap() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new();
        std::fs::write(dir.join("safe.data"), b"safe").unwrap();
        let image_path = dir.join("image.data");
        symlink("/dev/null", &image_path).unwrap();

        // Pin the blocked file, then simulate a cooperating process replacing
        // the path with a safe target before validation.
        let blocked_file = File::open(&image_path).unwrap();
        std::fs::remove_file(&image_path).unwrap();
        symlink("safe.data", &image_path).unwrap();

        assert_eq!(
            Err(PathError::InvalidData),
            validated_file_path(&path_bytes(&image_path), &blocked_file).map(|_| ())
        );

        // The pathname now resolves to the safe replacement, demonstrating
        // that the rejection above came from the already-open file handle.
        let safe_file = File::open(&image_path).unwrap();
        assert!(validated_file_path(&path_bytes(&image_path), &safe_file).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_unc_path_is_rejected_before_open() {
        let paths: &[&[u8]] = &[
            b"\\\\nonexistent-host.invalid\\share\\tty-graphics-protocol-image.data",
            b"//nonexistent-host.invalid/share/tty-graphics-protocol-image.data",
            b"\\\\?\\UNC\\nonexistent-host.invalid\\share\\image.data",
        ];

        for path in paths {
            let cmd = command(
                Transmission {
                    format: Format::Rgb,
                    medium: Medium::File,
                    compression: Compression::None,
                    width: 20,
                    height: 15,
                    image_id: 31,
                    ..Transmission::default()
                },
                path,
            );

            assert_eq!(
                Err(Error::InvalidData),
                LoadingImage::init(
                    &cmd,
                    Limits {
                        file: true,
                        temporary_file: TemporaryFile::Disabled,
                        shared_memory: false,
                    }
                )
                .map(|_| ())
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_device_namespace_paths_are_rejected_before_open() {
        let dir = TestDir::new();
        let filename = "tty-graphics-protocol-image.data";
        let path = dir.write(
            filename,
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );
        let real = real_path(&path);
        let dir_path = path_bytes(dir.path());

        // The verbatim, local device and NT namespace spellings all resolve
        // to the same real file, so rejecting them proves the check runs on
        // the raw path rather than on the canonical one.
        let prefixes = [r"\\?\", r"\\.\", r"\??\"];
        for prefix in prefixes {
            let path = format!("{prefix}{}", real.to_string_lossy());
            for medium in [Medium::File, Medium::TemporaryFile] {
                let cmd = command(
                    Transmission {
                        format: Format::Rgb,
                        medium,
                        compression: Compression::None,
                        width: 20,
                        height: 15,
                        image_id: 31,
                        ..Transmission::default()
                    },
                    path.as_bytes(),
                );

                assert_eq!(
                    Err(Error::InvalidData),
                    LoadingImage::init(&cmd, Limits::all_with_temp_dir(dir_path.clone()))
                        .map(|_| ())
                );
            }
        }

        // A named pipe reached through the local device namespace.
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            br"\\.\pipe\ghostty-kitty-graphics-test",
        );
        assert_eq!(
            Err(Error::InvalidData),
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(dir_path)).map(|_| ())
        );

        // Nothing above reached the temporary file deletion.
        assert!(path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_reserved_device_names_are_rejected_before_open() {
        let dir = TestDir::new();
        let dir_path = real_path(dir.path());

        for name in ["CON", "NUL.data", "com1", "LPT9.png", "AUX", "PRN."] {
            let path = dir_path.join(name);
            let cmd = command(
                Transmission {
                    format: Format::Rgb,
                    medium: Medium::File,
                    compression: Compression::None,
                    width: 20,
                    height: 15,
                    image_id: 31,
                    ..Transmission::default()
                },
                &path_bytes(&path),
            );

            assert_eq!(
                Err(Error::InvalidData),
                LoadingImage::init(
                    &cmd,
                    Limits {
                        file: true,
                        temporary_file: TemporaryFile::Disabled,
                        shared_memory: false,
                    }
                )
                .map(|_| ())
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_local_file_accepted_in_forward_slash_and_upper_case_spellings() {
        let dir = TestDir::new();
        let filename = "image.data";
        let path = dir.write(
            filename,
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );
        let real = real_path(&path).to_string_lossy().into_owned();

        let forward = real.replace('\\', "/");
        let upper = real.to_ascii_uppercase();

        for spelling in [forward, upper] {
            let cmd = command(
                Transmission {
                    format: Format::Rgb,
                    medium: Medium::File,
                    compression: Compression::None,
                    width: 20,
                    height: 15,
                    image_id: 31,
                    ..Transmission::default()
                },
                spelling.as_bytes(),
            );

            let mut loading = LoadingImage::init(
                &cmd,
                Limits {
                    file: true,
                    temporary_file: TemporaryFile::Disabled,
                    shared_memory: false,
                },
            )
            .unwrap();
            let image = loading.complete().unwrap();
            assert_eq!(Compression::None, image.compression);
        }

        assert!(path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_temporary_file_with_differently_spelled_directory() {
        let dir = TestDir::new();
        let filename = "tty-graphics-protocol-image.data";
        let path = dir.write(
            filename,
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );
        let dir_path = real_path(dir.path()).to_string_lossy().into_owned();
        let real = real_path(&path).to_string_lossy().into_owned();

        let dir_upper = dir_path.to_ascii_uppercase();
        let path_upper = real.to_ascii_uppercase();
        assert!(!is_path_in_dir(dir_upper.as_bytes(), real.as_bytes()) || dir_upper == dir_path);

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            path_upper.as_bytes(),
        );

        let mut loading =
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(dir_upper.into_bytes())).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);

        // Temporary file should be gone.
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_canonical_path_check_accepts_a_local_file_opened_through_a_device_spelling()
     {
        let dir = TestDir::new();
        let filename = "image.data";
        let path = dir.write(filename, b"safe");
        let real = real_path(&path);

        // readFile refuses this spelling before the open, but the post-open
        // check works from the canonical path and so does not care how the
        // file was reached: `\\.\C:\...` canonicalizes back to `C:\...`.
        let device_path = format!(r"\\.\{}", real.to_string_lossy());
        let file = File::open(&device_path).unwrap();

        let canon = validated_file_path(device_path.as_bytes(), &file).unwrap();
        assert_eq!(path_bytes(&real), canon);
    }

    #[cfg(windows)]
    #[test]
    fn image_load_windows_canonical_path_check_rejects_a_file_reached_through_a_unc_share() {
        let dir = TestDir::new();
        let filename = "image.data";
        let path = dir.write(filename, b"safe");
        let real = real_path(&path).to_string_lossy().into_owned();
        assert!(windows::is_drive_absolute(real.as_bytes()));

        // Reach the same local file through the loopback administrative
        // share. The share needs the server service and an administrative
        // token, so skip when the open fails.
        let mut chars = real.chars();
        let drive = chars.next().unwrap();
        let unc_path = format!(r"\\localhost\{drive}$\{}", &real[3..]);
        let file = match File::open(&unc_path) {
            Ok(file) => file,
            Err(_) => return,
        };

        assert_eq!(
            Err(PathError::Windows(windows::Error::NotDriveAbsolute)),
            validated_file_path(unc_path.as_bytes(), &file).map(|_| ())
        );
    }

    #[test]
    fn image_load_png_not_compressed_regular_file() {
        let dir = TestDir::new();
        let filename = "tty-graphics-protocol-image.data";
        let path = dir.write(
            filename,
            include_bytes!("testdata/image-png-none-50x76-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Png,
                medium: Medium::File,
                compression: Compression::None,
                width: 0,
                height: 0,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        let mut loading =
            LoadingImage::init(&cmd, Limits::all_with_temp_dir(path_bytes(dir.path()))).unwrap();
        let image = loading.complete().unwrap();
        assert_eq!(Compression::None, image.compression);
        assert_eq!(Format::Rgba, image.format);
        assert!(path.exists());
    }

    #[test]
    fn image_load_png_zlib_compressed_direct() {
        let data = include_bytes!("testdata/image-png-zlib_deflate-50x76-2147483647-raw.data");

        let cmd = command(
            Transmission {
                format: Format::Png,
                medium: Medium::Direct,
                compression: Compression::ZlibDeflate,
                image_id: 31,
                ..Transmission::default()
            },
            data,
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        let image = loading.complete().unwrap();

        assert_eq!(Compression::None, image.compression);
        assert_eq!(Format::Rgba, image.format);
        assert_eq!(50, image.width);
        assert_eq!(76, image.height);
    }

    #[test]
    fn image_load_png_rejects_oversized_image_before_allocation() {
        // Turn the small test PNG into a 32768x32767 image. Its decoded RGBA
        // size is over Kitty's 400 MiB limit.
        let mut data = *include_bytes!("testdata/image-png-none-50x76-2147483647-raw.data");
        data[16..20].copy_from_slice(&32768u32.to_be_bytes());
        data[20..24].copy_from_slice(&32767u32.to_be_bytes());
        let crc = png::crc32(&data[12..29]);
        data[29..33].copy_from_slice(&crc.to_be_bytes());

        let cmd = command(
            Transmission {
                format: Format::Png,
                medium: Medium::Direct,
                ..Transmission::default()
            },
            &data,
        );

        let mut loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        assert_eq!(Err(Error::InvalidData), loading.complete().map(|_| ()));
    }

    #[test]
    fn limits_direct_medium_always_allowed() {
        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::Direct,
                width: 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            },
            b"AAAA",
        );

        let loading = LoadingImage::init(&cmd, Limits::direct()).unwrap();
        loading.destroy();
    }

    #[test]
    fn limits_file_medium_blocked_by_limits() {
        let dir = TestDir::new();
        let path = dir.write(
            "image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        assert_eq!(
            Err(Error::UnsupportedMedium),
            LoadingImage::init(&cmd, Limits::direct()).map(|_| ())
        );
    }

    #[test]
    fn limits_file_medium_allowed_by_limits() {
        let dir = TestDir::new();
        let path = dir.write(
            "image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::File,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        let loading = LoadingImage::init(
            &cmd,
            Limits {
                file: true,
                temporary_file: TemporaryFile::Disabled,
                shared_memory: false,
            },
        )
        .unwrap();
        loading.destroy();
    }

    #[test]
    fn limits_temporary_file_medium_blocked_by_limits() {
        let dir = TestDir::new();
        let path = dir.write(
            "tty-graphics-protocol-image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        assert_eq!(
            Err(Error::UnsupportedMedium),
            LoadingImage::init(
                &cmd,
                Limits {
                    file: true,
                    temporary_file: TemporaryFile::Disabled,
                    shared_memory: true,
                }
            )
            .map(|_| ())
        );

        // File should still exist since we blocked before reading.
        assert!(path.exists());
    }

    #[test]
    fn limits_temporary_file_medium_allowed_by_limits() {
        let dir = TestDir::new();
        let path = dir.write(
            "tty-graphics-protocol-image.data",
            include_bytes!("testdata/image-rgb-none-20x15-2147483647-raw.data"),
        );

        let cmd = command(
            Transmission {
                format: Format::Rgb,
                medium: Medium::TemporaryFile,
                compression: Compression::None,
                width: 20,
                height: 15,
                image_id: 31,
                ..Transmission::default()
            },
            &path_bytes(&path),
        );

        let loading = LoadingImage::init(
            &cmd,
            Limits {
                file: false,
                temporary_file: TemporaryFile::Enabled {
                    directory: path_bytes(dir.path()),
                },
                shared_memory: false,
            },
        )
        .unwrap();
        loading.destroy();
    }
}
