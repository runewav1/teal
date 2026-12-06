//! Cell-aligned glyphs whose edges must meet the adjacent cell at any font size.

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const UP: u8 = 4;
const DOWN: u8 = 8;

/// Emit disjoint pixel rectangles `[left, top, right, bottom]` and coverage.
/// Returns false for characters that should still use the font atlas.
pub fn rectangles(
    codepoint: u32,
    [width, height]: [u32; 2],
    box_thickness: u32,
    mut emit: impl FnMut([u32; 4], u8),
) -> bool {
    let mut rect = |[left, top, right, bottom]: [u32; 4], coverage| {
        if left < right && top < bottom {
            emit([left, top, right, bottom], coverage);
        }
    };
    let eighths = |size, n| (size * n + 4) / 8;
    let mid_x = width.div_ceil(2);
    let mid_y = height.div_ceil(2);

    match codepoint {
        0x2580 => rect([0, 0, width, mid_y], 255),
        0x2581..=0x2588 => {
            // Use the same partition for upper/lower half blocks on odd grids.
            let top = eighths(height, 0x2588 - codepoint);
            rect([0, top, width, height], 255);
        }
        0x2589..=0x258F => rect([0, 0, eighths(width, 0x2590 - codepoint), height], 255),
        0x2590 => rect([mid_x, 0, width, height], 255),
        0x2591..=0x2593 => rect([0, 0, width, height], ((codepoint - 0x2590) * 64) as u8),
        0x2594 => rect([0, 0, width, eighths(height, 1)], 255),
        0x2595 => rect([width - eighths(width, 1), 0, width, height], 255),
        0x2596..=0x259F => {
            // Bits are top-left, top-right, bottom-left, bottom-right.
            const QUADRANTS: [u8; 10] = [
                0b0100, 0b1000, 0b0001, 0b1101, 0b1001, 0b0111, 0b1011, 0b0010, 0b0110, 0b1110,
            ];
            let mask = QUADRANTS[(codepoint - 0x2596) as usize];
            for (index, bounds) in [
                [0, 0, mid_x, mid_y],
                [mid_x, 0, width, mid_y],
                [0, mid_y, mid_x, height],
                [mid_x, mid_y, width, height],
            ]
            .into_iter()
            .enumerate()
            {
                if mask & (1 << index) != 0 {
                    rect(bounds, 255);
                }
            }
        }
        _ => {
            let Some((arms, weight)) = box_arms(codepoint) else {
                return false;
            };
            let [left, top, right, bottom] = stroke_bounds([width, height], box_thickness * weight);
            let y_start = if arms & UP != 0 { 0 } else { top };
            let y_end = if arms & DOWN != 0 { height } else { bottom };

            if arms & (LEFT | RIGHT) != 0 {
                let x_start = if arms & LEFT != 0 { 0 } else { left };
                let x_end = if arms & RIGHT != 0 { width } else { right };
                rect([x_start, top, x_end, bottom], 255);
                // Avoid doubling coverage where horizontal and vertical meet.
                rect([left, y_start, right, top], 255);
                rect([left, bottom, right, y_end], 255);
            } else {
                rect([left, y_start, right, y_end], 255);
            }
        }
    }
    true
}

fn stroke_bounds([width, height]: [u32; 2], thickness: u32) -> [u32; 4] {
    let stroke_x = thickness.clamp(1, width);
    let stroke_y = thickness.clamp(1, height);
    let left = (width - stroke_x) / 2;
    let top = (height - stroke_y) / 2;
    [left, top, left + stroke_x, top + stroke_y]
}

/// Antialiased light arc, using the same pixel-snapped strokes as `─` and `│`.
/// The mask is in cell coordinates, independent of the font baseline.
#[cfg(any(windows, test))]
pub(crate) fn rounded_corner(
    codepoint: u32,
    [width, height]: [u32; 2],
    thickness: u32,
) -> crate::font::RasterizedGlyph {
    use crate::font::{GlyphContent, RasterizedGlyph};
    use swash::zeno::{Command, Mask, Stroke};

    let [left, top, right, bottom] = stroke_bounds([width, height], thickness);
    let x = (left + right) as f32 * 0.5;
    let y = (top + bottom) as f32 * 0.5;
    let (edge_x, edge_y, square) = match codepoint {
        0x256D => (width as f32, height as f32, 0x250C), // ╭
        0x256E => (0.0, height as f32, 0x2510),          // ╮
        0x256F => (0.0, 0.0, 0x2518),                    // ╯
        0x2570 => (width as f32, 0.0, 0x2514),           // ╰
        _ => unreachable!("not a rounded corner"),
    };

    // Use the same radius for all four corners, even when the snapped center
    // is biased by half a pixel. Leave a straight lead-in at each cell edge.
    let radius = x.min(width as f32 - x).min(y).min(height as f32 - y) - 1.0;
    let stroke = (right - left) as f32;
    let data = if radius <= stroke * 0.5 || right - left != bottom - top {
        // Tiny cells may have no room for a curve; still join both neighbors.
        let mut data = vec![0; width as usize * height as usize];
        rectangles(square, [width, height], thickness, |[l, t, r, b], alpha| {
            for row in data
                .chunks_exact_mut(width as usize)
                .take(b as usize)
                .skip(t as usize)
            {
                row[l as usize..r as usize].fill(alpha);
            }
        });
        data
    } else {
        let dx = (edge_x - x).signum();
        let dy = (edge_y - y).signum();
        // Cubic approximation of a quarter circle, tangent to both arms.
        let control = radius * (1.0 - 0.552_284_8);
        let path = [
            Command::MoveTo((edge_x + dx, y).into()),
            Command::LineTo((x + dx * radius, y).into()),
            Command::CurveTo(
                (x + dx * control, y).into(),
                (x, y + dy * control).into(),
                (x, y + dy * radius).into(),
            ),
            Command::LineTo((x, edge_y + dy).into()),
        ];
        Mask::new(&path[..])
            .style(Stroke::new(stroke))
            .size(width, height)
            .render()
            .0
    };
    RasterizedGlyph {
        width,
        height,
        left: 0,
        top: 0,
        content: GlyphContent::Alpha,
        data,
    }
}

/// Solid, uniform-weight orthogonal lines.
const fn box_arms(codepoint: u32) -> Option<(u8, u32)> {
    let (arms, heavy) = match codepoint {
        0x2500 | 0x2501 => (LEFT | RIGHT, 0x2501),
        0x2502 | 0x2503 => (UP | DOWN, 0x2503),
        0x250C | 0x250F => (DOWN | RIGHT, 0x250F),
        0x2510 | 0x2513 => (DOWN | LEFT, 0x2513),
        0x2514 | 0x2517 => (UP | RIGHT, 0x2517),
        0x2518 | 0x251B => (UP | LEFT, 0x251B),
        0x251C | 0x2523 => (UP | DOWN | RIGHT, 0x2523),
        0x2524 | 0x252B => (UP | DOWN | LEFT, 0x252B),
        0x252C | 0x2533 => (LEFT | RIGHT | DOWN, 0x2533),
        0x2534 | 0x253B => (LEFT | RIGHT | UP, 0x253B),
        0x253C | 0x254B => (LEFT | RIGHT | UP | DOWN, 0x254B),
        0x2574 | 0x2578 => (LEFT, 0x2578),
        0x2575 | 0x2579 => (UP, 0x2579),
        0x2576 | 0x257A => (RIGHT, 0x257A),
        0x2577 | 0x257B => (DOWN, 0x257B),
        _ => return None,
    };
    Some((arms, if codepoint == heavy { 2 } else { 1 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_masks_join_straight_strokes_on_even_odd_and_tiny_grids() {
        for (size, thickness) in [
            ([3, 3], 1),
            ([4, 7], 1),
            ([7, 13], 1),
            ([8, 16], 2),
            ([15, 25], 3),
        ] {
            let [width, height] = size;
            let mut horizontal = [0; 4];
            let mut vertical = [0; 4];
            assert!(rectangles('─' as u32, size, thickness, |bounds, _| {
                horizontal = bounds
            }));
            assert!(rectangles('│' as u32, size, thickness, |bounds, _| {
                vertical = bounds
            }));
            for (corner, joins_right, joins_bottom) in [
                ('╭', true, true),
                ('╮', false, true),
                ('╯', false, false),
                ('╰', true, false),
            ] {
                let mask = rounded_corner(corner as u32, size, thickness);
                let x = if joins_right { width - 1 } else { 0 };
                let y = if joins_bottom { height - 1 } else { 0 };
                let pixel = |x, y| mask.data[(y * width + x) as usize];
                for row in 0..height {
                    let covered = (horizontal[1]..horizontal[3]).contains(&row);
                    assert_eq!(
                        pixel(x, row),
                        if covered { 255 } else { 0 },
                        "{corner} {size:?}"
                    );
                }
                for col in 0..width {
                    let covered = (vertical[0]..vertical[2]).contains(&col);
                    assert_eq!(
                        pixel(col, y),
                        if covered { 255 } else { 0 },
                        "{corner} {size:?}"
                    );
                }
                if width >= 7 {
                    assert!(
                        mask.data.iter().any(|a| (1..255).contains(a)),
                        "{corner} {size:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn blocks_partition_odd_cells_and_lines_match_at_cell_edges() {
        let raster = |codepoint| {
            let mut pixels = [[0; 7]; 13];
            assert!(rectangles(codepoint, [7, 13], 1, |[l, t, r, b], a| {
                for row in &mut pixels[t as usize..b as usize] {
                    for pixel in &mut row[l as usize..r as usize] {
                        assert_eq!(*pixel, 0, "overlapping glyph rectangles");
                        *pixel = a;
                    }
                }
            }));
            pixels
        };
        let upper = raster('▀' as u32);
        let lower = raster('▄' as u32);
        let left = raster('▌' as u32);
        let right = raster('▐' as u32);
        let solid = raster('█' as u32);
        for y in 0..13 {
            for x in 0..7 {
                assert_eq!(solid[y][x], 255);
                assert_eq!(upper[y][x] + lower[y][x], solid[y][x]);
                assert_eq!(left[y][x] + right[y][x], solid[y][x]);
            }
        }
        let cross = raster('┼' as u32);
        let horizontal = raster('─' as u32);
        let vertical = raster('│' as u32);
        assert_eq!(cross[0], vertical[12]);
        assert_eq!(cross[12], vertical[0]);
        for y in 0..13 {
            assert_eq!(cross[y][0], horizontal[y][6]);
            assert_eq!(cross[y][6], horizontal[y][0]);
        }
    }
}
