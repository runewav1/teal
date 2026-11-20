//! Render a line of shaped text to a BMP so the font pipeline can be
//! inspected without a window or a GPU.
//!
//! Usage:
//!   cargo run --example font_preview
//!   cargo run --example font_preview -- "text" 32 out.bmp "Cascadia Mono"
//!
//! The output is an opaque 32-bit BMP. Cell boundaries, the baseline,
//! underline, and strikethrough are drawn using the computed metrics.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use mina::font::{AtlasKind, FontStack, GlyphCache};

const BACKGROUND: [u8; 4] = [18, 20, 26, 255];
const GRID: [u8; 4] = [34, 37, 47, 255];

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let text = args
        .next()
        .unwrap_or_else(|| "Hello, World! 你好 😀 é".to_string());
    let size = args
        .next()
        .and_then(|value| value.parse::<f32>().ok())
        .unwrap_or(32.0);
    let output = args
        .next()
        .unwrap_or_else(|| "font-preview.bmp".to_string());
    let family = args.next();

    let mut cache = GlyphCache::new(FontStack::load(family.as_deref(), size)?);
    let metrics = *cache.metrics();
    let runs = cache.shape(&text);

    let advance: f32 = runs
        .iter()
        .flat_map(|run| run.glyphs.iter())
        .map(|glyph| glyph.x_advance)
        .sum();

    let margin = 16u32;
    let cell_width = metrics.cell_width.max(1);
    let cell_height = metrics.cell_height.max(1);
    let width = (advance.ceil().max(1.0) as u32 + 2 * margin).max(cell_width + 2 * margin);
    let height = cell_height + 2 * margin;
    let baseline = margin as i32 + (cell_height - metrics.cell_baseline) as i32;

    let mut canvas = Canvas::new(width, height, BACKGROUND);
    draw_grid(&mut canvas, margin, cell_width, cell_height, width);

    let mut pen_x = margin as f32;
    for run in &runs {
        for glyph in &run.glyphs {
            if let Some(region) = cache.glyph(run.face, glyph.glyph_id, false) {
                let page = match region.kind {
                    AtlasKind::Alpha => {
                        cache.atlas().alpha().pages()[region.page as usize].pixels()
                    }
                    AtlasKind::Color => {
                        cache.atlas().color().pages()[region.page as usize].pixels()
                    }
                };
                let bpp = region.kind.bytes_per_pixel();
                let page_width = 1024usize;
                let draw_x = pen_x.round() as i32 + glyph.x_offset.round() as i32 + region.left;
                let draw_y = baseline - region.top;

                for row in 0..region.height {
                    for col in 0..region.width {
                        let offset = ((region.y + row) as usize * page_width
                            + (region.x + col) as usize)
                            * bpp;
                        let pixel = match region.kind {
                            AtlasKind::Alpha => {
                                let alpha = page[offset];
                                [255, 255, 255, alpha]
                            }
                            AtlasKind::Color => [
                                page[offset],
                                page[offset + 1],
                                page[offset + 2],
                                page[offset + 3],
                            ],
                        };
                        canvas.blend(draw_x + col as i32, draw_y + row as i32, pixel);
                    }
                }
            }
            pen_x += glyph.x_advance;
        }
    }

    let text_width = (pen_x - margin as f32).max(0.0) as u32;
    canvas.fill_rect(
        margin as i32,
        margin as i32 + metrics.underline_position as i32,
        text_width,
        metrics.underline_thickness.max(1),
        [70, 90, 130, 110],
    );

    canvas
        .save_bmp(Path::new(&output))
        .with_context(|| format!("failed to write {output}"))?;

    println!(
        "font={:?} size={} cell={}x{} baseline={} underline={}x{} strike={}x{}",
        cache.stack().primary_face().family,
        size,
        metrics.cell_width,
        metrics.cell_height,
        metrics.cell_baseline,
        metrics.underline_position,
        metrics.underline_thickness,
        metrics.strikethrough_position,
        metrics.strikethrough_thickness,
    );
    println!("wrote {output} ({width}x{height})");
    Ok(())
}

fn draw_grid(canvas: &mut Canvas, margin: u32, cell_width: u32, cell_height: u32, width: u32) {
    let columns = (width.saturating_sub(2 * margin)) / cell_width + 1;
    for column in 0..=columns {
        let x = margin as i32 + column as i32 * cell_width as i32;
        canvas.fill_rect(x, margin as i32, 1, cell_height, GRID);
    }
    canvas.fill_rect(
        margin as i32,
        margin as i32,
        width.saturating_sub(2 * margin),
        1,
        GRID,
    );
    canvas.fill_rect(
        margin as i32,
        margin as i32 + cell_height as i32,
        width.saturating_sub(2 * margin),
        1,
        GRID,
    );
}

struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 4]>,
}

impl Canvas {
    fn new(width: u32, height: u32, background: [u8; 4]) -> Self {
        Self {
            width,
            height,
            pixels: vec![background; width as usize * height as usize],
        }
    }

    fn blend(&mut self, x: i32, y: i32, source: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let index = y as usize * self.width as usize + x as usize;
        let destination = &mut self.pixels[index];
        let alpha = source[3] as u32;
        let inverse = 255 - alpha;
        for channel in 0..3 {
            destination[channel] = ((source[channel] as u32 * alpha
                + destination[channel] as u32 * inverse)
                / 255) as u8;
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, color: [u8; 4]) {
        for row in 0..height {
            for col in 0..width {
                self.blend(x + col as i32, y + row as i32, color);
            }
        }
    }

    fn save_bmp(&self, path: &Path) -> io::Result<()> {
        let image_size = self.width * self.height * 4;
        let file_size = 54 + image_size;
        let mut file = File::create(path)?;

        file.write_all(b"BM")?;
        file.write_all(&file_size.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&54u32.to_le_bytes())?;
        file.write_all(&40u32.to_le_bytes())?;
        file.write_all(&(self.width as i32).to_le_bytes())?;
        file.write_all(&(self.height as i32).to_le_bytes())?;
        file.write_all(&1u16.to_le_bytes())?;
        file.write_all(&32u16.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&image_size.to_le_bytes())?;
        file.write_all(&2835i32.to_le_bytes())?;
        file.write_all(&2835i32.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;

        for row in (0..self.height).rev() {
            for col in 0..self.width {
                let pixel = self.pixels[row as usize * self.width as usize + col as usize];
                file.write_all(&[pixel[2], pixel[1], pixel[0], 255])?;
            }
        }
        Ok(())
    }
}
