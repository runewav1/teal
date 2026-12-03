//! CPU glyph atlases.
//!
//! Glyphs are packed into fixed-size pages with a one-pixel border so a
//! linear texture filter cannot sample neighbouring glyphs. Alpha and color
//! glyphs use separate pages because the renderer uploads them as different
//! texture formats.

use std::collections::HashMap;

use super::raster::{GlyphContent, GlyphKey, RasterizedGlyph};

/// Edge length of one atlas page.
pub const PAGE_SIZE: u32 = 1024;

const PADDING: u32 = 1;

/// Which atlas a region belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtlasKind {
    /// One byte per pixel.
    Alpha,

    /// Four bytes per pixel, RGBA.
    Color,
}

impl AtlasKind {
    /// Bytes per pixel in this atlas.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Alpha => 1,
            Self::Color => 4,
        }
    }
}

/// A dirty rectangle within an atlas page, for GPU upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRegion {
    pub(crate) fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Self {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }
}

/// One page of packed glyphs.
pub struct AtlasPage {
    kind: AtlasKind,
    pixels: Vec<u8>,
    shelves: Vec<Shelf>,
    dirty: Option<DirtyRegion>,
}

struct Shelf {
    y: u32,
    height: u32,
    next_x: u32,
}

impl AtlasPage {
    fn new(kind: AtlasKind) -> Self {
        Self {
            kind,
            pixels: vec![0; PAGE_SIZE as usize * PAGE_SIZE as usize * kind.bytes_per_pixel()],
            shelves: Vec::new(),
            dirty: None,
        }
    }

    /// The page's pixel format.
    pub const fn kind(&self) -> AtlasKind {
        self.kind
    }

    /// Page width in pixels.
    pub const fn width(&self) -> u32 {
        PAGE_SIZE
    }

    /// Page height in pixels.
    pub const fn height(&self) -> u32 {
        PAGE_SIZE
    }

    /// Tightly packed page pixels.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Pending dirtiness, if anything has changed since the last upload.
    pub const fn dirty(&self) -> Option<DirtyRegion> {
        self.dirty
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width > PAGE_SIZE || height > PAGE_SIZE {
            return None;
        }
        for shelf in &mut self.shelves {
            if height <= shelf.height && shelf.next_x + width <= PAGE_SIZE {
                let x = shelf.next_x;
                shelf.next_x += width;
                return Some((x, shelf.y));
            }
        }

        let y = self
            .shelves
            .last()
            .map(|shelf| shelf.y + shelf.height)
            .unwrap_or(0);
        if y + height > PAGE_SIZE {
            return None;
        }
        self.shelves.push(Shelf {
            y,
            height,
            next_x: width,
        });
        Some((0, y))
    }

    fn copy_glyph(&mut self, x: u32, y: u32, glyph: &RasterizedGlyph) {
        let bpp = self.kind.bytes_per_pixel();
        let dst_x = x + PADDING;
        let dst_y = y + PADDING;
        for row in 0..glyph.height {
            let src_start = row as usize * glyph.stride();
            let src = &glyph.data[src_start..src_start + glyph.width as usize * bpp];
            let dst_start = ((dst_y + row) as usize * PAGE_SIZE as usize + dst_x as usize) * bpp;
            self.pixels[dst_start..dst_start + src.len()].copy_from_slice(src);
        }

        let region = DirtyRegion {
            x,
            y,
            width: glyph.width + 2 * PADDING,
            height: glyph.height + 2 * PADDING,
        };
        self.dirty = Some(match self.dirty {
            Some(dirty) => dirty.union(region),
            None => region,
        });
    }

    const fn take_dirty(&mut self) -> Option<DirtyRegion> {
        self.dirty.take()
    }
}

/// A placed glyph inside an atlas page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasRegion {
    /// Page index inside the atlas.
    pub page: u32,

    /// X coordinate of the glyph (not including padding).
    pub x: u32,

    /// Y coordinate of the glyph (not including padding).
    pub y: u32,

    /// Glyph width in pixels.
    pub width: u32,

    /// Glyph height in pixels.
    pub height: u32,

    /// Horizontal offset from the pen origin.
    pub left: i32,

    /// Vertical offset from the baseline to the top of the glyph.
    pub top: i32,

    /// Atlas containing this region.
    pub kind: AtlasKind,
}

impl AtlasRegion {
    /// Normalized texture coordinates for the glyph, using the default page
    /// size: `[u0, v0, u1, v1]`.
    pub fn uv(self) -> [f32; 4] {
        self.uv_for_page(PAGE_SIZE)
    }

    /// Normalized texture coordinates for a custom page size.
    pub fn uv_for_page(self, page_size: u32) -> [f32; 4] {
        let size = page_size.max(1) as f32;
        [
            self.x as f32 / size,
            self.y as f32 / size,
            (self.x + self.width) as f32 / size,
            (self.y + self.height) as f32 / size,
        ]
    }
}

/// One format-specific atlas.
pub struct Atlas {
    kind: AtlasKind,
    pages: Vec<AtlasPage>,
    regions: HashMap<GlyphKey, AtlasRegion>,
}

impl Atlas {
    /// Create an empty atlas.
    pub fn new(kind: AtlasKind) -> Self {
        Self {
            kind,
            pages: Vec::new(),
            regions: HashMap::new(),
        }
    }

    /// The atlas format.
    pub const fn kind(&self) -> AtlasKind {
        self.kind
    }

    /// Pages in allocation order.
    pub fn pages(&self) -> &[AtlasPage] {
        &self.pages
    }

    /// Mutable pages, for a backend that needs to upload them.
    pub fn pages_mut(&mut self) -> &mut [AtlasPage] {
        &mut self.pages
    }

    /// A previously placed glyph.
    pub fn get(&self, key: &GlyphKey) -> Option<&AtlasRegion> {
        self.regions.get(key)
    }

    /// Place a glyph, returning `None` for an empty glyph.
    pub fn insert(&mut self, key: GlyphKey, glyph: &RasterizedGlyph) -> Option<AtlasRegion> {
        if glyph.is_empty() {
            return None;
        }
        if let Some(region) = self.regions.get(&key) {
            return Some(*region);
        }

        let width = glyph.width + 2 * PADDING;
        let height = glyph.height + 2 * PADDING;

        let (page_index, x, y) = self
            .pages
            .iter_mut()
            .enumerate()
            .find_map(|(index, page)| page.allocate(width, height).map(|(x, y)| (index, x, y)))
            .or_else(|| {
                let mut page = AtlasPage::new(self.kind);
                let (x, y) = page.allocate(width, height)?;
                self.pages.push(page);
                Some((self.pages.len() - 1, x, y))
            })?;

        let page = &mut self.pages[page_index];
        page.copy_glyph(x, y, glyph);

        let region = AtlasRegion {
            page: page_index as u32,
            x: x + PADDING,
            y: y + PADDING,
            width: glyph.width,
            height: glyph.height,
            left: glyph.left,
            top: glyph.top,
            kind: self.kind,
        };
        self.regions.insert(key, region);
        Some(region)
    }

    /// Take every dirty page region for upload.
    pub fn take_dirty(&mut self) -> Vec<(u32, DirtyRegion)> {
        let mut dirty = Vec::new();
        for (index, page) in self.pages.iter_mut().enumerate() {
            if let Some(region) = page.take_dirty() {
                dirty.push((index as u32, region));
            }
        }
        dirty
    }

    /// Number of placed glyphs.
    pub fn len(&self) -> usize {
        self.regions.len()
    }

    /// Whether the atlas has no glyphs.
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }
}

/// The alpha and color atlases used by one renderer.
pub struct AtlasSet {
    alpha: Atlas,
    color: Atlas,
}

impl AtlasSet {
    /// Create empty atlases.
    pub fn new() -> Self {
        Self {
            alpha: Atlas::new(AtlasKind::Alpha),
            color: Atlas::new(AtlasKind::Color),
        }
    }

    /// The alpha atlas.
    pub const fn alpha(&self) -> &Atlas {
        &self.alpha
    }

    /// The color atlas.
    pub const fn color(&self) -> &Atlas {
        &self.color
    }

    /// A previously placed glyph in either atlas.
    pub fn get(&self, key: &GlyphKey) -> Option<&AtlasRegion> {
        self.alpha.get(key).or_else(|| self.color.get(key))
    }

    /// Place a glyph in the atlas matching its pixel format.
    pub fn insert(&mut self, key: GlyphKey, glyph: &RasterizedGlyph) -> Option<AtlasRegion> {
        match glyph.content {
            GlyphContent::Alpha => self.alpha.insert(key, glyph),
            GlyphContent::Color => self.color.insert(key, glyph),
        }
    }

    /// Take dirty regions from both atlases.
    pub fn take_dirty(&mut self) -> Vec<(AtlasKind, u32, DirtyRegion)> {
        let mut dirty = Vec::new();
        dirty.extend(
            self.alpha
                .take_dirty()
                .into_iter()
                .map(|(page, region)| (AtlasKind::Alpha, page, region)),
        );
        dirty.extend(
            self.color
                .take_dirty()
                .into_iter()
                .map(|(page, region)| (AtlasKind::Color, page, region)),
        );
        dirty
    }
}

impl Default for AtlasSet {
    fn default() -> Self {
        Self::new()
    }
}
