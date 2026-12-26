//! CPU glyph atlases.
//!
//! Glyphs are packed into fixed-size pages using a bottom-left skyline. New
//! glyphs prefer the newest page, but can fill gaps on older pages. A one-pixel
//! border prevents linear texture filtering from sampling neighbouring glyphs.
//! Alpha and color pages use different texture formats.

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
    skyline: Vec<SkylineSpan>,
    dirty: Option<DirtyRegion>,
}

/// A horizontal interval at one height. Spans cover the page from left to right.
struct SkylineSpan {
    x: u32,
    end_x: u32,
    y: u32,
}

impl AtlasPage {
    fn new(kind: AtlasKind) -> Self {
        Self {
            kind,
            pixels: vec![0; PAGE_SIZE as usize * PAGE_SIZE as usize * kind.bytes_per_pixel()],
            skyline: vec![SkylineSpan {
                x: 0,
                end_x: PAGE_SIZE,
                y: 0,
            }],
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
        debug_assert!((1..=PAGE_SIZE).contains(&width) && (1..=PAGE_SIZE).contains(&height));
        let mut best_y = PAGE_SIZE - height + 1;
        let mut best = None;
        let mut next = 0;
        'candidate: while next < self.skyline.len() {
            let start = next;
            next += 1;
            let end_x = self.skyline[start].x + width;
            if end_x > PAGE_SIZE {
                break;
            }

            let mut y = 0;
            for (offset, span) in self.skyline[start..].iter().enumerate() {
                let end = start + offset;
                if span.y >= best_y {
                    // Every candidate through this span still intersects it,
                    // so none can beat the existing placement.
                    next = end + 1;
                    continue 'candidate;
                }
                y = y.max(span.y);
                if span.end_x >= end_x {
                    best = Some((start, end));
                    best_y = y;
                    break;
                }
            }
            if best_y == 0 {
                break;
            }
        }

        let (start, end) = best?;
        let x = self.skyline[start].x;
        let end_x = x + width;
        let top = best_y + height;
        let last_end_x = self.skyline[end].end_x;
        let last_y = self.skyline[end].y;
        self.skyline[start] = SkylineSpan { x, end_x, y: top };
        if end_x == last_end_x {
            self.skyline.drain(start + 1..end + 1);
        } else {
            let remainder = SkylineSpan {
                x: end_x,
                end_x: last_end_x,
                y: last_y,
            };
            if start == end {
                self.skyline.insert(start + 1, remainder);
            } else {
                self.skyline[end] = remainder;
                self.skyline.drain(start + 1..end);
            }
        }

        // Keep the skyline compact by joining adjacent spans at the same height.
        if self
            .skyline
            .get(start + 1)
            .is_some_and(|span| span.y == top)
        {
            let right = self.skyline.remove(start + 1);
            self.skyline[start].end_x = right.end_x;
        }
        if start > 0 && self.skyline[start - 1].y == top {
            let placed = self.skyline.remove(start);
            self.skyline[start - 1].end_x = placed.end_x;
        }
        Some((x, best_y))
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
        self.dirty = Some(self.dirty.map_or(region, |dirty| dirty.union(region)));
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
        let region = self.place(glyph)?;
        self.regions.insert(key, region);
        Some(region)
    }

    fn place(&mut self, glyph: &RasterizedGlyph) -> Option<AtlasRegion> {
        let width = glyph.width.checked_add(2 * PADDING)?;
        let height = glyph.height.checked_add(2 * PADDING)?;
        if width > PAGE_SIZE || height > PAGE_SIZE {
            return None;
        }

        let (page_index, x, y) = self
            .pages
            .iter_mut()
            .enumerate()
            .rev()
            .find_map(|(index, page)| page.allocate(width, height).map(|(x, y)| (index, x, y)))
            .or_else(|| {
                let mut page = AtlasPage::new(self.kind);
                let (x, y) = page.allocate(width, height)?;
                self.pages.push(page);
                Some((self.pages.len() - 1, x, y))
            })?;

        let page = &mut self.pages[page_index];
        page.copy_glyph(x, y, glyph);

        Some(AtlasRegion {
            page: page_index as u32,
            x: x + PADDING,
            y: y + PADDING,
            width: glyph.width,
            height: glyph.height,
            left: glyph.left,
            top: glyph.top,
            kind: self.kind,
        })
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
    #[cfg(any(windows, target_os = "linux"))]
    cell_masks: HashMap<(u32, [u32; 2], u32), AtlasRegion>,
}

impl AtlasSet {
    /// Create empty atlases.
    pub fn new() -> Self {
        Self {
            alpha: Atlas::new(AtlasKind::Alpha),
            color: Atlas::new(AtlasKind::Color),
            #[cfg(any(windows, target_os = "linux"))]
            cell_masks: HashMap::new(),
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

    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn cell_mask(
        &mut self,
        codepoint: u32,
        size: [u32; 2],
        thickness: u32,
        rasterize: impl FnOnce() -> RasterizedGlyph,
    ) -> Option<AtlasRegion> {
        let key = (codepoint, size, thickness);
        if let Some(region) = self.cell_masks.get(&key) {
            return Some(*region);
        }
        if size
            .into_iter()
            .any(|axis| !(1..=PAGE_SIZE - 2 * PADDING).contains(&axis))
        {
            return None;
        }
        let region = self.alpha.place(&rasterize())?;
        self.cell_masks.insert(key, region);
        Some(region)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::{FaceId, PixelSize};

    #[test]
    fn skyline_places_glyphs_at_the_lowest_span_and_merges_neighbors() {
        let mut page = AtlasPage::new(AtlasKind::Alpha);
        assert_eq!(page.allocate(600, 400), Some((0, 0)));
        assert_eq!(page.allocate(424, 200), Some((600, 0)));
        assert_eq!(page.allocate(200, 200), Some((600, 200)));
        assert_eq!(page.allocate(224, 200), Some((800, 200)));
        assert_eq!(page.skyline.len(), 1);
        assert_eq!(page.allocate(PAGE_SIZE, 624), Some((0, 400)));
        assert_eq!(page.allocate(1, 1), None);
    }

    #[test]
    fn atlas_prefers_newest_page_and_backfills_older_pages() {
        let mut atlas = Atlas::new(AtlasKind::Alpha);
        let mut insert = |glyph_id, width, height| {
            atlas
                .insert(
                    GlyphKey {
                        face: FaceId(0),
                        glyph_id,
                        size: PixelSize::from_px(16.0),
                        bold: false,
                        italic: false,
                    },
                    &RasterizedGlyph {
                        width,
                        height,
                        left: 0,
                        top: 0,
                        content: GlyphContent::Alpha,
                        data: vec![255; (width * height) as usize],
                    },
                )
                .unwrap()
        };

        let first = insert(1, 1022, 600);
        assert_eq!(first.page, 0);
        assert_eq!(insert(2, 1022, 500).page, 1);
        assert_eq!(insert(3, 1022, 100).page, 1);
        assert_eq!(insert(4, 1022, 398).page, 1);
        let backfilled = insert(5, 1022, 200);
        assert_eq!((backfilled.page, backfilled.x, backfilled.y), (0, 1, 603));
        assert_eq!(atlas.pages().len(), 2);
        assert_eq!(atlas.pages()[0].pixels()[PAGE_SIZE as usize + 1], 255);
        assert_eq!(atlas.pages()[0].pixels()[PAGE_SIZE as usize], 0);
    }
}
