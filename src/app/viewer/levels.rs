//! Decoded image pyramid. Only the native level is needed for export.
use super::{ImagePixels, ViewerTile, next_generation};
use crate::renderer::SurfaceRect;
use crate::terminal::kitty::{graphics_command::Format, graphics_pixel::rgba_from_format};
use image::RgbaImage;

const TILE: u32 = 1024;

#[derive(Clone)]
pub(super) struct Level {
    pub width: u32,
    pub height: u32,
    pub tiles: Vec<ViewerTile>,
}

impl Level {
    pub fn inline(generation: u64, pixels: ImagePixels) -> Self {
        Self {
            width: pixels.width,
            height: pixels.height,
            tiles: vec![ViewerTile {
                generation,
                core: SurfaceRect {
                    width: pixels.width,
                    height: pixels.height,
                    ..Default::default()
                },
                pixels,
                origin: [0, 0],
            }],
        }
    }

    fn tiled(image: &RgbaImage) -> Self {
        let (width, height) = image.dimensions();
        let mut tiles = Vec::new();
        for y in (0..height).step_by(TILE as usize) {
            for x in (0..width).step_by(TILE as usize) {
                let core = SurfaceRect {
                    x,
                    y,
                    width: TILE.min(width - x),
                    height: TILE.min(height - y),
                };
                let x = x.saturating_sub(1);
                let y = y.saturating_sub(1);
                let w = (core.x + core.width + 1).min(width) - x;
                let h = (core.y + core.height + 1).min(height) - y;
                let mut data = Vec::with_capacity((w * h * 4) as usize);
                for row in y..y + h {
                    let offset = ((row * width + x) * 4) as usize;
                    data.extend_from_slice(&image.as_raw()[offset..offset + (w * 4) as usize]);
                }
                tiles.push(ViewerTile {
                    core,
                    origin: [x, y],
                    generation: next_generation(),
                    pixels: ImagePixels {
                        width: w,
                        height: h,
                        format: Format::Rgba,
                        data: data.into(),
                    },
                });
            }
        }
        Self {
            width,
            height,
            tiles,
        }
    }

    pub fn rgba(&self) -> Vec<u8> {
        if let [tile] = self.tiles.as_slice() {
            return rgba_from_format(tile.pixels.format, &tile.pixels.data);
        }
        let mut data = vec![0; (self.width * self.height * 4) as usize];
        for tile in &self.tiles {
            let [x, y] = tile.origin;
            let stride = (tile.pixels.width * 4) as usize;
            for (row, bytes) in tile.pixels.data.chunks_exact(stride).enumerate() {
                let offset = (((y + row as u32) * self.width + x) * 4) as usize;
                data[offset..offset + stride].copy_from_slice(bytes);
            }
        }
        data
    }
}

pub(super) fn pyramid(mut image: RgbaImage) -> (Level, Vec<Level>) {
    let native = Level::tiled(&image);
    let mut levels = Vec::new();
    while image.width().max(image.height()) > 256 {
        image = half(&image);
        levels.push(Level::tiled(&image));
    }
    (native, levels)
}

// Weight color by coverage so invisible texels do not tint the preview.
fn half(image: &RgbaImage) -> RgbaImage {
    let (w, h) = image.dimensions();
    RgbaImage::from_fn(w.div_ceil(2), h.div_ceil(2), |x, y| {
        let mut rgb = [0u32; 3];
        let mut alpha = 0;
        let mut count = 0;
        for j in 2 * y..(2 * y + 2).min(h) {
            for i in 2 * x..(2 * x + 2).min(w) {
                let pixel = image.get_pixel(i, j);
                let a = u32::from(pixel[3]);
                alpha += a;
                count += 1;
                for c in 0..3 {
                    rgb[c] += u32::from(pixel[c]) * a;
                }
            }
        }
        let [r, g, b] = rgb.map(|c| ((c + alpha / 2) / alpha.max(1)) as u8);
        image::Rgba([r, g, b, ((alpha + count / 2) / count) as u8])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_round_trip_beyond_single_texture_limits() {
        let image = RgbaImage::from_fn(32769, 3, |x, y| image::Rgba([x as u8, y as u8, 0, 255]));
        let (native, levels) = pyramid(image.clone());
        assert_eq!(native.tiles.len(), 33);
        assert_eq!(native.tiles[0].pixels.width, TILE + 1);
        assert_eq!(native.tiles[1].origin, [TILE - 1, 0]);
        let view = crate::renderer::ViewerImage {
            tiles: &native.tiles,
            level_size: [32769, 3],
            dst: [-4096., 0., 32769. * 8., 24.],
            clip: SurfaceRect {
                width: 8192,
                height: 24,
                ..Default::default()
            },
        };
        let mut draws = view.visible();
        let (_, left, first) = draws.next().unwrap();
        let (_, right, second) = draws.next().unwrap();
        assert_eq!(left[0] + left[2] - right[0], 16.);
        assert_eq!(first.x + first.width, second.x);
        assert_eq!(first.width + second.width, 8192);
        assert!(draws.next().is_none());
        assert_eq!(native.rgba(), image.into_raw());
        assert!(levels.last().unwrap().width <= 256);
    }

    #[test]
    fn transparent_pixels_do_not_bleed_into_preview() {
        let image = RgbaImage::from_raw(2, 1, vec![255, 0, 0, 0, 0, 255, 0, 255]).unwrap();
        assert_eq!(half(&image).into_raw(), [0, 255, 0, 128]);
    }
}
