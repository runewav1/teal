//! Kitty graphics protocol Unicode placeholder handling.
//!
//! This is a port of `src/terminal/kitty/graphics_unicode.zig`.
//!
//! # Divergence from Ghostty
//!
//! The row/column diacritic lookup uses a binary search over the sorted table
//! rather than Ghostty's dense byte table plus sparse search. The values are
//! identical.
//!
//! `IncompletePlacement` uses `u32` for IDs and indices instead of Zig's
//! `u21`/`u24`/`u8` narrowing types, matching the rest of the port.
//!
//! The render-placement tests use the ported `Screen` directly instead of
//! `Terminal`; the geometric inputs (image, cell size, virtual placement) are
//! the same as upstream.

use super::graphics_image::Image;
use super::graphics_render::Placement as RenderPlacement;
use super::graphics_storage::Placement as StoragePlacement;
use crate::terminal::pagelist::Pin;
use crate::terminal::size::CellCountInt;
use crate::terminal::style::{ColorValue, Style};

/// Codepoint for the Unicode placeholder character.
pub const PLACEHOLDER: u32 = 0x10EEEE;

/// A virtual placement represented by one or more placeholder cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The top-left pin of the placement.
    pub pin: Pin,

    /// The image ID and placement ID encoded by the cell colors.
    pub image_id: u32,
    pub placement_id: u32,

    /// The starting row/column within the image for this fragment.
    pub col: u32,
    pub row: u32,

    /// The size in cells of this virtual placement fragment.
    pub width: u32,
    pub height: u32,
}

/// A virtual placement error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A computed grid dimension does not fit in a terminal cell count.
    PlacementGridOutOfBounds,
}

/// Result type for virtual placement operations.
pub type Result<T> = std::result::Result<T, Error>;

impl Placement {
    /// Convert this virtual placement into a render placement.
    ///
    /// `target` is the virtual placement the cells show, from
    /// [`ImageStorage::placeholder_target`](super::graphics_storage::ImageStorage::placeholder_target).
    pub fn render_placement(
        &self,
        target: &StoragePlacement,
        img: &Image,
        cell_width: u32,
        cell_height: u32,
    ) -> Result<RenderPlacement> {
        let grid = grid(target, img, cell_width, cell_height)?;

        let img_width_f64 = f64::from(img.width);
        let img_height_f64 = f64::from(img.height);

        // Fit the source image into the grid while preserving aspect ratio,
        // centering it where necessary.
        let mut p_scale_x_offset = 0.0;
        let mut p_scale_y_offset = 0.0;
        let p_scale_x_scale;
        let p_scale_y_scale;

        let p_rows_px = f64::from(u32::from(grid.rows) * cell_height);
        let p_cols_px = f64::from(u32::from(grid.columns) * cell_width);
        if img_width_f64 * p_rows_px > img_height_f64 * p_cols_px {
            // Image is wider than the grid; fit width and center height.
            let x_scale = p_cols_px / img_width_f64.max(1.0);
            p_scale_x_scale = x_scale;
            p_scale_y_scale = x_scale;
            p_scale_y_offset = f64::mul_add(img_height_f64, -p_scale_y_scale, p_rows_px) / 2.0;
        } else {
            // Image is taller than the grid; fit height and center width.
            let y_scale = p_rows_px / img_height_f64.max(1.0);
            p_scale_x_scale = y_scale;
            p_scale_y_scale = y_scale;
            p_scale_x_offset = f64::mul_add(img_width_f64, -p_scale_x_scale, p_cols_px) / 2.0;
        }

        // Scale the original image according to the aspect ratio and padding.
        let img_scaled_x_offset = p_scale_x_offset / p_scale_x_scale;
        let img_scaled_y_offset = p_scale_y_offset / p_scale_y_scale;
        let img_scaled_width = f64::mul_add(img_scaled_x_offset, 2.0, img_width_f64);
        let img_scaled_height = f64::mul_add(img_scaled_y_offset, 2.0, img_height_f64);

        let vp_width = f64::from(self.width);
        let vp_height = f64::from(self.height);
        let vp_col = f64::from(self.col);
        let vp_row = f64::from(self.row);
        let p_grid_cols = f64::from(grid.columns);
        let p_grid_rows = f64::from(grid.rows);

        let mut src_x = img_scaled_width * (vp_col / p_grid_cols);
        let mut src_y = img_scaled_height * (vp_row / p_grid_rows);
        let mut src_width = img_scaled_width * (vp_width / p_grid_cols);
        let mut src_height = img_scaled_height * (vp_height / p_grid_rows);

        // The destination rectangle. Offsets are from the top-left cell.
        let mut dest_x_offset = 0.0;
        let mut dest_y_offset = 0.0;
        let mut dest_width = f64::from(self.width * cell_width);
        let mut dest_height = f64::from(self.height * cell_height);

        if src_y < img_scaled_y_offset {
            // The source starts in the top offset area.
            let offset = img_scaled_y_offset - src_y;
            src_height -= offset;
            dest_y_offset = offset;
            dest_height = f64::mul_add(offset, -p_scale_y_scale, dest_height);
            src_y = 0.0;

            if src_height > img_height_f64 {
                src_height = img_height_f64;
                dest_height = img_height_f64 * p_scale_y_scale;
            }
        } else if src_y + src_height > img_scaled_height - img_scaled_y_offset {
            // The source ends in the bottom offset area.
            src_y -= img_scaled_y_offset;
            src_height = img_scaled_height - img_scaled_y_offset - src_y;
            src_height -= img_scaled_y_offset;
            dest_height = src_height * p_scale_y_scale;
        } else {
            src_y -= img_scaled_y_offset;
        }

        if src_x < img_scaled_x_offset {
            let offset = img_scaled_x_offset - src_x;
            src_width -= offset;
            dest_x_offset = offset;
            dest_width = f64::mul_add(offset, -p_scale_x_scale, dest_width);
            src_x = 0.0;

            if src_width > img_width_f64 {
                src_width = img_width_f64;
                dest_width = img_width_f64 * p_scale_x_scale;
            }
        } else if src_x + src_width > img_scaled_width - img_scaled_x_offset {
            src_x -= img_scaled_x_offset;
            src_width = img_scaled_width - img_scaled_x_offset - src_x;
            src_width -= img_scaled_x_offset;
            dest_width = src_width * p_scale_x_scale;
        } else {
            src_x -= img_scaled_x_offset;
        }

        if src_width <= 0.0 || src_height <= 0.0 {
            return Ok(RenderPlacement::new(self.pin));
        }

        Ok(RenderPlacement {
            top_left: self.pin,
            offset_x: round_u32(dest_x_offset * p_scale_x_scale),
            offset_y: round_u32(dest_y_offset * p_scale_y_scale),
            source_x: round_u32(src_x),
            source_y: round_u32(src_y),
            source_width: round_u32(src_width),
            source_height: round_u32(src_height),
            dest_width: round_u32(dest_width),
            dest_height: round_u32(dest_height),
        })
    }
}

/// The placement information encoded by a single placeholder cell.
///
/// Missing diacritics may continue the run to the left, which is why this is
/// "incomplete" until a caller groups cells into a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompletePlacement {
    /// Lower 24 bits of the image ID, from the foreground color.
    pub image_id_low: u32,
    /// Higher 8 bits of the image ID, from the third diacritic.
    pub image_id_high: Option<u8>,
    /// Placement ID, from the underline color.
    pub placement_id: Option<u32>,
    /// Starting row and column within the image, from diacritics.
    pub row: Option<u32>,
    pub col: Option<u32>,
    /// The run width so far in cells.
    pub width: u32,
}

impl IncompletePlacement {
    /// Read placement information from a placeholder cell's style and
    /// combining characters.
    pub fn new(style: &Style, cps: &[u32]) -> Self {
        let mut result = Self {
            image_id_low: color_to_id(style.fg_color()),
            image_id_high: None,
            placement_id: {
                let id = color_to_id(style.underline_color());
                if id != 0 { Some(id) } else { None }
            },
            row: None,
            col: None,
            width: 1,
        };

        if let Some(&cp) = cps.first() {
            result.row = get_index(cp);

            if let Some(&cp) = cps.get(1) {
                result.col = get_index(cp);

                if let Some(&cp) = cps.get(2)
                    && let Some(high) = get_index(cp)
                    && let Ok(high) = u8::try_from(high)
                {
                    result.image_id_high = Some(high);
                }
            }
        }

        result
    }

    /// Begin a run: a missing row or column is zero because there is nothing
    /// to its left to continue.
    pub fn start(self) -> Self {
        Self {
            row: Some(self.row.unwrap_or(0)),
            col: Some(self.col.unwrap_or(0)),
            ..self
        }
    }

    /// Append another cell to this run. Returns false if incompatible.
    pub fn append(&mut self, other: &Self) -> bool {
        if !self.can_append(other) {
            return false;
        }
        self.width += 1;
        true
    }

    fn can_append(&self, other: &Self) -> bool {
        self.image_id_low == other.image_id_low
            && self.placement_id == other.placement_id
            && (other.row.is_none() || other.row == self.row)
            && (other.col.is_none() || other.col == self.col.map(|col| col + self.width))
            && (other.image_id_high.is_none() || other.image_id_high == self.image_id_high)
    }

    /// The full image ID: low 24 bits from the foreground color and the
    /// optional high 8 bits from the third diacritic.
    pub fn image_id(&self) -> u32 {
        self.image_id_low | (u32::from(self.image_id_high.unwrap_or(0)) << 24)
    }
}

/// Convert a style color to a Kitty graphics ID.
fn color_to_id(c: crate::terminal::style::Color) -> u32 {
    match c.value() {
        ColorValue::None => 0,
        ColorValue::Palette(v) => u32::from(v),
        ColorValue::Rgb(rgb) => {
            (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)
        }
    }
}

/// Get the zero-based row/column index for a diacritic codepoint.
pub fn get_index(cp: u32) -> Option<u32> {
    DIACRITICS.binary_search(&cp).ok().map(|index| index as u32)
}

fn grid(
    placement: &StoragePlacement,
    image: &Image,
    cell_width: u32,
    cell_height: u32,
) -> Result<Grid> {
    let mut rows = placement.rows;
    let mut columns = placement.columns;
    if rows == 0 {
        rows = image.height.div_ceil(cell_height.max(1));
    }
    if columns == 0 {
        columns = image.width.div_ceil(cell_width.max(1));
    }

    let rows = CellCountInt::try_from(rows).map_err(|_| Error::PlacementGridOutOfBounds)?;
    let columns = CellCountInt::try_from(columns).map_err(|_| Error::PlacementGridOutOfBounds)?;
    Ok(Grid { rows, columns })
}

/// A cell grid size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Grid {
    rows: CellCountInt,
    columns: CellCountInt,
}

const fn round_u32(value: f64) -> u32 {
    value.round() as u32
}

/// Row/column diacritics used by the Unicode placement feature.
///
/// The index into this sorted array is the encoded row/column value.
pub const DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7,
    0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
    0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE,
    0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
    0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1,
    0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186,
    0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::graphics_storage::{ImageStorage, Location};
    use crate::terminal::screen::{Options, Screen};

    #[test]
    fn unicode_diacritic_sorted() {
        assert!(DIACRITICS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn unicode_diacritic() {
        assert_eq!(Some(30), get_index(0x483));
        assert_eq!(Some(294), get_index(0x1D242));
    }

    #[test]
    fn unicode_diacritic_lookup_matches_table() {
        for (i, &cp) in DIACRITICS.iter().enumerate() {
            assert_eq!(Some(i as u32), get_index(cp), "cp=U+{cp:X}");
        }

        for cp in 0..0x1E000u32 {
            if DIACRITICS.contains(&cp) {
                continue;
            }
            assert_eq!(None, get_index(cp), "cp=U+{cp:X}");
        }
    }

    fn screen() -> Screen {
        Screen::init(Options {
            cols: 100,
            rows: 100,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn setup(s: &mut Screen, cols: u32, rows: u32) -> (ImageStorage, Image) {
        let mut storage = ImageStorage::default();
        storage
            .add_image(
                &mut s.pages,
                Image {
                    id: 1,
                    width: 500,
                    height: 306,
                    ..Image::default()
                },
            )
            .unwrap();
        storage
            .add_placement(
                &mut s.pages,
                1,
                0,
                StoragePlacement {
                    location: Location::Virtual,
                    columns: cols,
                    rows,
                    ..StoragePlacement::default()
                },
            )
            .unwrap();
        let stored = storage.image_by_id(1).unwrap();
        let image = Image {
            id: stored.id,
            width: stored.width,
            height: stored.height,
            ..Image::default()
        };
        (storage, image)
    }

    #[test]
    fn unicode_render_placement_dog_4x2() {
        let mut s = screen();
        let (storage, image) = setup(&mut s, 4, 2);
        let target = storage.placeholder_target(1, 0).unwrap().placement;

        let row1 = Placement {
            pin: s.cursor_pin(),
            image_id: 1,
            placement_id: 0,
            col: 0,
            row: 0,
            width: 4,
            height: 1,
        };
        let rp = row1.render_placement(&target, &image, 36, 80).unwrap();
        assert_eq!(0, rp.offset_x);
        assert_eq!(36, rp.offset_y);
        assert_eq!(0, rp.source_x);
        assert_eq!(0, rp.source_y);
        assert_eq!(500, rp.source_width);
        assert_eq!(153, rp.source_height);
        assert_eq!(144, rp.dest_width);
        assert_eq!(44, rp.dest_height);

        let row2 = Placement { row: 1, ..row1 };
        let rp = row2.render_placement(&target, &image, 36, 80).unwrap();
        assert_eq!(0, rp.offset_x);
        assert_eq!(0, rp.offset_y);
        assert_eq!(0, rp.source_x);
        assert_eq!(153, rp.source_y);
        assert_eq!(500, rp.source_width);
        assert_eq!(153, rp.source_height);
        assert_eq!(144, rp.dest_width);
        assert_eq!(44, rp.dest_height);
    }

    #[test]
    fn unicode_render_placement_dog_2x2_with_blank_cells() {
        let mut s = screen();
        let (storage, image) = setup(&mut s, 2, 2);
        let target = storage.placeholder_target(1, 0).unwrap().placement;

        let row1 = Placement {
            pin: s.cursor_pin(),
            image_id: 1,
            placement_id: 0,
            col: 0,
            row: 0,
            width: 4,
            height: 1,
        };
        let rp = row1.render_placement(&target, &image, 36, 80).unwrap();
        assert_eq!(0, rp.offset_x);
        assert_eq!(58, rp.offset_y);
        assert_eq!(0, rp.source_x);
        assert_eq!(0, rp.source_y);
        assert_eq!(500, rp.source_width);
        assert_eq!(153, rp.source_height);
        assert_eq!(72, rp.dest_width);
        assert_eq!(22, rp.dest_height);

        let row2 = Placement { row: 1, ..row1 };
        let rp = row2.render_placement(&target, &image, 36, 80).unwrap();
        assert_eq!(0, rp.offset_x);
        assert_eq!(0, rp.offset_y);
        assert_eq!(0, rp.source_x);
        assert_eq!(153, rp.source_y);
        assert_eq!(500, rp.source_width);
        assert_eq!(153, rp.source_height);
        assert_eq!(72, rp.dest_width);
        assert_eq!(22, rp.dest_height);
    }

    #[test]
    fn unicode_render_placement_dog_1x1() {
        let mut s = screen();
        let (storage, image) = setup(&mut s, 1, 1);
        let target = storage.placeholder_target(1, 0).unwrap().placement;

        let p = Placement {
            pin: s.cursor_pin(),
            image_id: 1,
            placement_id: 0,
            col: 0,
            row: 0,
            width: 4,
            height: 1,
        };
        let rp = p.render_placement(&target, &image, 36, 80).unwrap();
        assert_eq!(0, rp.offset_x);
        assert_eq!(29, rp.offset_y);
        assert_eq!(0, rp.source_x);
        assert_eq!(0, rp.source_y);
        assert_eq!(500, rp.source_width);
        assert_eq!(306, rp.source_height);
        assert_eq!(36, rp.dest_width);
        assert_eq!(22, rp.dest_height);
    }
}
