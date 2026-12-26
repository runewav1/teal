//! Cell-aligned glyphs whose edges must meet the adjacent cell at any font size.

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const UP: u8 = 4;
const DOWN: u8 = 8;

/// Custom font mappings take priority over built-in terminal graphics.
pub(super) fn builtin(cache: &crate::font::GlyphCache, cp: u32) -> bool {
    matches!(cp, 0x2500..=0x259f | 0x2800..=0x28ff | 0xe0b0..=0xe0b3 | 0x1fb00..=0x1fb3b)
        && !cache.stack().has_mapping(cp)
}

/// Cache curved strokes, Braille dots and Powerline separators as one mask
/// per cell shape, independent of the selected font and its side bearings.
#[cfg(any(windows, target_os = "linux"))]
pub(super) fn mask(
    cache: &mut crate::font::GlyphCache,
    cp: u32,
    size: [u32; 2],
    thickness: u32,
) -> Option<crate::font::AtlasRegion> {
    if !matches!(cp, 0x256d..=0x2573 | 0x2801..=0x28ff | 0xe0b0..=0xe0b3) {
        return None;
    }
    cache.cell_mask(cp, size, thickness, || match cp {
        0x256d..=0x2570 => rounded_corner(cp, size, thickness),
        0x2571..=0x2573 => diagonal(cp, size, thickness),
        _ => symbol(cp, size, thickness),
    })
}

#[cfg(any(windows, target_os = "linux", test))]
fn symbol(cp: u32, [width, height]: [u32; 2], thickness: u32) -> crate::font::RasterizedGlyph {
    let (w, h) = (width as f32, height as f32);
    let mut data = vec![0; (width * height) as usize];
    for (i, pixel) in data.iter_mut().enumerate() {
        let x = (i as u32 % width) as f32 + 0.5;
        let y = (i as u32 / width) as f32 + 0.5;
        let distance = if cp <= 0x28ff {
            // Unicode numbers the first three dots down each column, then
            // the bottom pair left to right.
            let col = (x * 2. / w) as usize;
            let row = (y * 4. / h) as usize;
            let bit = [[0, 1, 2, 6], [3, 4, 5, 7]][col][row];
            if cp & (1 << bit) == 0 {
                continue;
            }
            let dx = x - (col as f32 + 0.5) * w / 2.;
            let dy = y - (row as f32 + 0.5) * h / 4.;
            (w / 2.).min(h / 4.) * 0.35 - dx.hypot(dy)
        } else {
            let x = if cp >= 0xe0b2 { w - x } else { x };
            let slope = 2. * w / h;
            let edge = (w - x - (y - h / 2.).abs() * slope) / slope.hypot(1.);
            if cp & 1 == 0 {
                edge
            } else {
                thickness as f32 / 2. - edge.abs()
            }
        };
        *pixel = ((distance + 0.5).clamp(0., 1.) * 255.).round() as u8;
    }
    crate::font::RasterizedGlyph {
        width,
        height,
        left: 0,
        top: 0,
        content: crate::font::GlyphContent::Alpha,
        data,
    }
}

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
        0x2800 => {} // Braille pattern blank
        0x1fb00..=0x1fb3b => {
            // Sextants count in row-major bit order, omitting the two
            // existing half blocks (masks 21 and 42).
            let mut bits = codepoint - 0x1fb00 + 1;
            bits += u32::from(bits >= 21);
            bits += u32::from(bits >= 42);
            for row in 0..3 {
                let top = (row * height + 1) / 3;
                let bottom = ((row + 1) * height + 1) / 3;
                if bits & 1 != 0 {
                    rect([0, top, mid_x, bottom], 255);
                }
                if bits & 2 != 0 {
                    rect([mid_x, top, width, bottom], 255);
                }
                bits >>= 2;
            }
        }
        0x2504..=0x250B | 0x254C..=0x254F => {
            let (horizontal, count, weight) = dash_spec(codepoint);
            let thickness = box_thickness * weight;
            let [left, top, right, bottom] = stroke_bounds([width, height], thickness);
            let (spans, count) = dash_spans(
                if horizontal { width } else { height },
                count,
                thickness,
                horizontal,
            );
            for &(start, end) in &spans[..count] {
                if horizontal {
                    rect([start, top, end, bottom], 255);
                } else {
                    rect([left, start, right, end], 255);
                }
            }
        }
        0x2550..=0x256C => {
            let Some(styles) = double_arms(codepoint) else {
                return false;
            };
            let rects = double_rects(styles, [width, height], box_thickness);
            union_rects(&rects.list[..rects.len], &mut rect);
        }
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
            let Some(weights) = box_arms(codepoint) else {
                return false;
            };
            draw_arms(weights, [width, height], box_thickness, &mut rect);
        }
    }
    true
}

const MAX_RECTS: usize = 8;

#[derive(Default)]
struct Rects {
    list: [[u32; 4]; MAX_RECTS],
    len: usize,
}

impl Rects {
    fn push(&mut self, [left, top, right, bottom]: [u32; 4]) {
        if left < right && top < bottom && self.len < self.list.len() {
            self.list[self.len] = [left, top, right, bottom];
            self.len += 1;
        }
    }
}

/// Emit the disjoint union of `rects`, merging adjacent cells per scanline.
fn union_rects(rects: &[[u32; 4]], mut emit: impl FnMut([u32; 4], u8)) {
    let mut xs = [0; MAX_RECTS * 2];
    let mut ys = [0; MAX_RECTS * 2];
    let (mut nx, mut ny) = (0, 0);
    for rect in rects {
        insert_unique(&mut xs, &mut nx, rect[0]);
        insert_unique(&mut xs, &mut nx, rect[2]);
        insert_unique(&mut ys, &mut ny, rect[1]);
        insert_unique(&mut ys, &mut ny, rect[3]);
    }
    for row in ys[..ny].windows(2) {
        let (top, bottom) = (row[0], row[1]);
        let mut run = None;
        for col in xs[..nx].windows(2) {
            let (left, right) = (col[0], col[1]);
            let covered = rects.iter().any(|rect| {
                rect[0] <= left && right <= rect[2] && rect[1] <= top && bottom <= rect[3]
            });
            match (run, covered) {
                (None, true) => run = Some(left),
                (Some(start), false) => {
                    emit([start, top, left, bottom], 255);
                    run = None;
                }
                _ => {}
            }
        }
        if let Some(start) = run {
            emit([start, top, xs[nx - 1], bottom], 255);
        }
    }
}

fn insert_unique(values: &mut [u32; MAX_RECTS * 2], len: &mut usize, value: u32) {
    let position = values[..*len]
        .iter()
        .position(|&candidate| candidate >= value)
        .unwrap_or(*len);
    if position < *len && values[position] == value {
        return;
    }
    if *len < values.len() {
        values.copy_within(position..*len, position + 1);
        values[position] = value;
        *len += 1;
    }
}

fn draw_arms(
    [wl, wr, wu, wd]: [u8; 4],
    [width, height]: [u32; 2],
    box_thickness: u32,
    mut rect: impl FnMut([u32; 4], u8),
) {
    let mut weight = 0;
    let mut mixed = false;
    for candidate in [wl, wr, wu, wd] {
        if candidate != 0 {
            if weight == 0 {
                weight = candidate;
            } else if weight != candidate {
                mixed = true;
            }
        }
    }
    if weight == 0 {
        return;
    }

    if !mixed {
        let arms = if wl != 0 { LEFT } else { 0 }
            | if wr != 0 { RIGHT } else { 0 }
            | if wu != 0 { UP } else { 0 }
            | if wd != 0 { DOWN } else { 0 };
        let [left, top, right, bottom] =
            stroke_bounds([width, height], box_thickness * u32::from(weight));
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
        return;
    }

    let light = stroke_bounds([width, height], box_thickness);
    let heavy = stroke_bounds([width, height], box_thickness * 2);
    let (v_light_left, v_light_right) = (light[0], light[2]);
    let (v_heavy_left, v_heavy_right) = (heavy[0], heavy[2]);
    let (h_light_top, h_light_bottom) = (light[1], light[3]);
    let (h_heavy_top, h_heavy_bottom) = (heavy[1], heavy[3]);

    // A light arm reaches through the band it meets; the heavy arm stays at
    // its own edge so the thicker band covers the junction.
    let left_end = if wu == 2 || wd == 2 {
        v_heavy_right
    } else if wu != wd || wl == wr || (wu == 0 && wd == 0) {
        v_light_right
    } else {
        v_light_left
    };
    let right_start = if wu == 2 || wd == 2 {
        v_heavy_left
    } else if wu != wd || wr == wl || (wu == 0 && wd == 0) {
        v_light_left
    } else {
        v_light_right
    };
    let up_end = if wl == 2 || wr == 2 {
        h_heavy_bottom
    } else if wl != wr || wu == wd || (wl == 0 && wr == 0) {
        h_light_bottom
    } else {
        h_light_top
    };
    let down_start = if wl == 2 || wr == 2 {
        h_heavy_top
    } else if wl != wr || wd == wu || (wl == 0 && wr == 0) {
        h_light_top
    } else {
        h_light_bottom
    };

    let mut rects = Rects::default();
    if wl != 0 {
        let (top, bottom) = if wl == 2 {
            (h_heavy_top, h_heavy_bottom)
        } else {
            (h_light_top, h_light_bottom)
        };
        rects.push([0, top, left_end, bottom]);
    }
    if wr != 0 {
        let (top, bottom) = if wr == 2 {
            (h_heavy_top, h_heavy_bottom)
        } else {
            (h_light_top, h_light_bottom)
        };
        rects.push([right_start, top, width, bottom]);
    }
    if wu != 0 {
        let (left, right) = if wu == 2 {
            (v_heavy_left, v_heavy_right)
        } else {
            (v_light_left, v_light_right)
        };
        rects.push([left, 0, right, up_end]);
    }
    if wd != 0 {
        let (left, right) = if wd == 2 {
            (v_heavy_left, v_heavy_right)
        } else {
            (v_light_left, v_light_right)
        };
        rects.push([left, down_start, right, height]);
    }
    union_rects(&rects.list[..rects.len], &mut rect);
}

/// Per-direction double-line styles: none, light, double.
const fn double_arms(codepoint: u32) -> Option<[u8; 4]> {
    let styles = match codepoint {
        0x2550 => [2, 2, 0, 0],
        0x2551 => [0, 0, 2, 2],
        0x2552 => [0, 2, 0, 1],
        0x2553 => [0, 1, 0, 2],
        0x2554 => [0, 2, 0, 2],
        0x2555 => [2, 0, 0, 1],
        0x2556 => [1, 0, 0, 2],
        0x2557 => [2, 0, 0, 2],
        0x2558 => [0, 2, 1, 0],
        0x2559 => [0, 1, 2, 0],
        0x255A => [0, 2, 2, 0],
        0x255B => [2, 0, 1, 0],
        0x255C => [1, 0, 2, 0],
        0x255D => [2, 0, 2, 0],
        0x255E => [0, 2, 1, 1],
        0x255F => [0, 1, 2, 2],
        0x2560 => [0, 2, 2, 2],
        0x2561 => [2, 0, 1, 1],
        0x2562 => [1, 0, 2, 2],
        0x2563 => [2, 0, 2, 2],
        0x2564 => [2, 2, 0, 1],
        0x2565 => [1, 1, 0, 2],
        0x2566 => [2, 2, 0, 2],
        0x2567 => [2, 2, 1, 0],
        0x2568 => [1, 1, 2, 0],
        0x2569 => [2, 2, 2, 0],
        0x256A => [2, 2, 1, 1],
        0x256B => [1, 1, 2, 2],
        0x256C => [2, 2, 2, 2],
        _ => return None,
    };
    Some(styles)
}

fn double_rects(
    [left, right, up, down]: [u8; 4],
    [width, height]: [u32; 2],
    box_thickness: u32,
) -> Rects {
    let thickness = box_thickness.max(1);
    let h_light_top = height.saturating_sub(thickness) / 2;
    let h_light_bottom = (h_light_top + thickness).min(height);
    let h_double_top = h_light_top.saturating_sub(thickness);
    let h_double_bottom = (h_light_bottom + thickness).min(height);
    let v_light_left = width.saturating_sub(thickness) / 2;
    let v_light_right = (v_light_left + thickness).min(width);
    let v_double_left = v_light_left.saturating_sub(thickness);
    let v_double_right = (v_light_right + thickness).min(width);

    let up_bottom = if left != right || down == up {
        if left == 2 || right == 2 {
            h_double_bottom
        } else {
            h_light_bottom
        }
    } else if left == 0 && right == 0 {
        h_light_bottom
    } else {
        h_light_top
    };
    let down_top = if left != right || up == down {
        if left == 2 || right == 2 {
            h_double_top
        } else {
            h_light_top
        }
    } else if left == 0 && right == 0 {
        h_light_top
    } else {
        h_light_bottom
    };
    let left_right = if up != down || left == right {
        if up == 2 || down == 2 {
            v_double_right
        } else {
            v_light_right
        }
    } else if up == 0 && down == 0 {
        v_light_right
    } else {
        v_light_left
    };
    let right_left = if up != down || right == left {
        if up == 2 || down == 2 {
            v_double_left
        } else {
            v_light_left
        }
    } else if up == 0 && down == 0 {
        v_light_left
    } else {
        v_light_right
    };

    let mut rects = Rects::default();
    match up {
        1 => rects.push([v_light_left, 0, v_light_right, up_bottom]),
        2 => {
            let left_bottom = if left == 2 { h_light_top } else { up_bottom };
            let right_bottom = if right == 2 { h_light_top } else { up_bottom };
            rects.push([v_double_left, 0, v_light_left, left_bottom]);
            rects.push([v_light_right, 0, v_double_right, right_bottom]);
        }
        _ => {}
    }
    match right {
        1 => rects.push([right_left, h_light_top, width, h_light_bottom]),
        2 => {
            let top_left = if up == 2 { v_light_right } else { right_left };
            let bottom_left = if down == 2 { v_light_right } else { right_left };
            rects.push([top_left, h_double_top, width, h_light_top]);
            rects.push([bottom_left, h_light_bottom, width, h_double_bottom]);
        }
        _ => {}
    }
    match down {
        1 => rects.push([v_light_left, down_top, v_light_right, height]),
        2 => {
            let left_top = if left == 2 { h_light_bottom } else { down_top };
            let right_top = if right == 2 { h_light_bottom } else { down_top };
            rects.push([v_double_left, left_top, v_light_left, height]);
            rects.push([v_light_right, right_top, v_double_right, height]);
        }
        _ => {}
    }
    match left {
        1 => rects.push([0, h_light_top, left_right, h_light_bottom]),
        2 => {
            let top_right = if up == 2 { v_light_left } else { left_right };
            let bottom_right = if down == 2 { v_light_left } else { left_right };
            rects.push([0, h_double_top, top_right, h_light_top]);
            rects.push([0, h_light_bottom, bottom_right, h_double_bottom]);
        }
        _ => {}
    }
    rects
}

fn dash_spec(codepoint: u32) -> (bool, u32, u32) {
    match codepoint {
        0x2504 => (true, 3, 1),
        0x2505 => (true, 3, 2),
        0x2506 => (false, 3, 1),
        0x2507 => (false, 3, 2),
        0x2508 => (true, 4, 1),
        0x2509 => (true, 4, 2),
        0x250A => (false, 4, 1),
        0x250B => (false, 4, 2),
        0x254C => (true, 2, 1),
        0x254D => (true, 2, 2),
        0x254E => (false, 2, 1),
        0x254F => (false, 2, 2),
        _ => unreachable!("not a dashed box glyph"),
    }
}

/// Dash spans for one axis. Horizontal dashes are centered with half gaps at
/// both cell edges; vertical dashes keep a full gap at the bottom so tiling
/// joins without uneven gaps.
fn dash_spans(size: u32, count: u32, thickness: u32, horizontal: bool) -> ([(u32, u32); 4], usize) {
    let mut spans = [(0, 0); 4];
    if size < 2 * count {
        spans[0] = (0, size);
        return (spans, 1);
    }
    let gap = 4.max(thickness).min(size / (2 * count));
    let total_dash = size - count * gap;
    let dash = total_dash / count;
    let mut extra = total_dash % count;
    let mut at = if horizontal { gap / 2 } else { 0 };
    let mut len = 0;
    for _ in 0..count {
        let mut end = at + dash;
        if extra > 0 {
            extra -= 1;
            end += 1;
        }
        let end = end.min(size);
        if at < end {
            spans[len] = (at, end);
            len += 1;
        }
        at = end + gap;
    }
    (spans, len)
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
#[cfg(any(windows, target_os = "linux", test))]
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

/// Antialiased diagonal strokes, clipped to the cell like Windows Terminal.
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn diagonal(
    codepoint: u32,
    [width, height]: [u32; 2],
    thickness: u32,
) -> crate::font::RasterizedGlyph {
    use crate::font::{GlyphContent, RasterizedGlyph};
    use swash::zeno::{Command, Mask, Stroke};

    let (width_f, height_f) = (width as f32, height as f32);
    // Overshoot by half a slope so the stroke covers the clipped corners.
    let x = (width_f / height_f).min(1.0) * 0.5;
    let y = (height_f / width_f).min(1.0) * 0.5;
    let mut path = Vec::with_capacity(4);
    if codepoint == 0x2571 || codepoint == 0x2573 {
        path.push(Command::MoveTo((width_f + x, -y).into()));
        path.push(Command::LineTo((-x, height_f + y).into()));
    }
    if codepoint == 0x2572 || codepoint == 0x2573 {
        path.push(Command::MoveTo((-x, -y).into()));
        path.push(Command::LineTo((width_f + x, height_f + y).into()));
    }
    let data = Mask::new(&path[..])
        .style(Stroke::new(thickness.max(1) as f32))
        .size(width, height)
        .render()
        .0;
    RasterizedGlyph {
        width,
        height,
        left: 0,
        top: 0,
        content: GlyphContent::Alpha,
        data,
    }
}

/// Per-direction stroke weights, ordered left, right, up, down.
const fn box_arms(codepoint: u32) -> Option<[u8; 4]> {
    let arms = match codepoint {
        0x2500 => [1, 1, 0, 0],
        0x2501 => [2, 2, 0, 0],
        0x2502 => [0, 0, 1, 1],
        0x2503 => [0, 0, 2, 2],
        0x250C => [0, 1, 0, 1],
        0x250D => [0, 2, 0, 1],
        0x250E => [0, 1, 0, 2],
        0x250F => [0, 2, 0, 2],
        0x2510 => [1, 0, 0, 1],
        0x2511 => [2, 0, 0, 1],
        0x2512 => [1, 0, 0, 2],
        0x2513 => [2, 0, 0, 2],
        0x2514 => [0, 1, 1, 0],
        0x2515 => [0, 2, 1, 0],
        0x2516 => [0, 1, 2, 0],
        0x2517 => [0, 2, 2, 0],
        0x2518 => [1, 0, 1, 0],
        0x2519 => [2, 0, 1, 0],
        0x251A => [1, 0, 2, 0],
        0x251B => [2, 0, 2, 0],
        0x251C => [0, 1, 1, 1],
        0x251D => [0, 2, 1, 1],
        0x251E => [0, 1, 2, 1],
        0x251F => [0, 1, 1, 2],
        0x2520 => [0, 1, 2, 2],
        0x2521 => [0, 2, 2, 1],
        0x2522 => [0, 2, 1, 2],
        0x2523 => [0, 2, 2, 2],
        0x2524 => [1, 0, 1, 1],
        0x2525 => [2, 0, 1, 1],
        0x2526 => [1, 0, 2, 1],
        0x2527 => [1, 0, 1, 2],
        0x2528 => [1, 0, 2, 2],
        0x2529 => [2, 0, 2, 1],
        0x252A => [2, 0, 1, 2],
        0x252B => [2, 0, 2, 2],
        0x252C => [1, 1, 0, 1],
        0x252D => [2, 1, 0, 1],
        0x252E => [1, 2, 0, 1],
        0x252F => [2, 2, 0, 1],
        0x2530 => [1, 1, 0, 2],
        0x2531 => [2, 1, 0, 2],
        0x2532 => [1, 2, 0, 2],
        0x2533 => [2, 2, 0, 2],
        0x2534 => [1, 1, 1, 0],
        0x2535 => [2, 1, 1, 0],
        0x2536 => [1, 2, 1, 0],
        0x2537 => [2, 2, 1, 0],
        0x2538 => [1, 1, 2, 0],
        0x2539 => [2, 1, 2, 0],
        0x253A => [1, 2, 2, 0],
        0x253B => [2, 2, 2, 0],
        0x253C => [1, 1, 1, 1],
        0x253D => [2, 1, 1, 1],
        0x253E => [1, 2, 1, 1],
        0x253F => [2, 2, 1, 1],
        0x2540 => [1, 1, 2, 1],
        0x2541 => [1, 1, 1, 2],
        0x2542 => [1, 1, 2, 2],
        0x2543 => [2, 1, 2, 1],
        0x2544 => [1, 2, 2, 1],
        0x2545 => [2, 1, 1, 2],
        0x2546 => [1, 2, 1, 2],
        0x2547 => [2, 2, 2, 1],
        0x2548 => [2, 2, 1, 2],
        0x2549 => [2, 1, 2, 2],
        0x254A => [1, 2, 2, 2],
        0x254B => [2, 2, 2, 2],
        0x2574 => [1, 0, 0, 0],
        0x2575 => [0, 0, 1, 0],
        0x2576 => [0, 1, 0, 0],
        0x2577 => [0, 0, 0, 1],
        0x2578 => [2, 0, 0, 0],
        0x2579 => [0, 0, 2, 0],
        0x257A => [0, 2, 0, 0],
        0x257B => [0, 0, 0, 2],
        0x257C => [1, 2, 0, 0],
        0x257D => [0, 0, 1, 2],
        0x257E => [2, 1, 0, 0],
        0x257F => [0, 0, 2, 1],
        _ => return None,
    };
    Some(arms)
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
    fn braille_and_separators_follow_grid_coordinates() {
        for (bit, x, y) in [(0, 2, 2), (3, 7, 2), (6, 2, 17), (7, 7, 17)] {
            let glyph = symbol(0x2800 | (1 << bit), [10, 20], 1);
            assert_eq!(glyph.data[y * 10 + x], 255);
            assert_eq!(glyph.data.iter().filter(|&&a| a > 0).count(), 21);
        }
        for cp in [0xe0b0, 0xe0b1] {
            let right = symbol(cp, [9, 18], 1);
            let left = symbol(cp + 2, [9, 18], 1);
            assert!(right.data.iter().eq(left.data.iter().rev()));
        }
    }

    #[test]
    fn sextants_are_distinct_on_odd_grids() {
        let mut masks = std::collections::HashSet::new();
        for cp in (0x1fb00..=0x1fb3b).chain([0x258c, 0x2590]) {
            assert!(masks.insert(rasterize(cp, [9, 17], 1)));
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

    fn rasterize(codepoint: u32, size: [u32; 2], thickness: u32) -> Vec<Vec<u8>> {
        let [width, height] = size;
        let mut pixels = vec![vec![0; width as usize]; height as usize];
        assert!(rectangles(
            codepoint,
            size,
            thickness,
            |[left, top, right, bottom], alpha| {
                for row in pixels.iter_mut().take(bottom as usize).skip(top as usize) {
                    for pixel in row.iter_mut().take(right as usize).skip(left as usize) {
                        assert_eq!(*pixel, 0, "overlapping rectangles for {codepoint:#X}");
                        *pixel = alpha;
                    }
                }
            }
        ));
        pixels
    }

    #[test]
    fn new_box_glyphs_are_disjoint_and_reach_their_arms() {
        const SIZES: [[u32; 2]; 4] = [[3, 3], [7, 13], [8, 16], [9, 17]];
        let codepoints = (0x2504..=0x250B)
            .chain(0x250D..=0x250E)
            .chain(0x2519..=0x251A)
            .chain(0x251D..=0x2522)
            .chain(0x2525..=0x252A)
            .chain(0x252D..=0x2532)
            .chain(0x2535..=0x253A)
            .chain(0x253D..=0x254A)
            .chain(0x254C..=0x254F)
            .chain(0x2550..=0x256C)
            .chain(0x257C..=0x257F);
        for codepoint in codepoints {
            let styles = box_arms(codepoint).or_else(|| double_arms(codepoint));
            for size in SIZES {
                let pixels = rasterize(codepoint, size, 1);
                let [width, height] = size;
                let ink = |x: u32, y: u32| pixels[y as usize][x as usize] != 0;
                if let Some([left, right, up, down]) = styles {
                    if left != 0 {
                        assert!((0..height).any(|y| ink(0, y)), "{codepoint:#X} left");
                    }
                    if right != 0 {
                        assert!(
                            (0..height).any(|y| ink(width - 1, y)),
                            "{codepoint:#X} right"
                        );
                    }
                    if up != 0 {
                        assert!((0..width).any(|x| ink(x, 0)), "{codepoint:#X} up");
                    }
                    if down != 0 {
                        assert!(
                            (0..width).any(|x| ink(x, height - 1)),
                            "{codepoint:#X} down"
                        );
                    }
                } else {
                    assert!(pixels.iter().flatten().any(|&pixel| pixel != 0));
                }
            }
        }
    }

    #[test]
    fn dashes_follow_the_tiled_gap_pattern() {
        // Triple dashes: two thirds ink, half gaps at both cell edges.
        for (size, expected) in [
            ([3, 3], &[0, 1, 2][..]),
            ([7, 13], &[0, 1, 3, 5][..]),
            ([8, 16], &[0, 1, 3, 4, 6][..]),
            ([9, 17], &[0, 1, 3, 4, 6, 7][..]),
        ] {
            let pixels = rasterize(0x2504, size, 1);
            let y = (size[1] - 1) / 2;
            let ink: Vec<_> = (0..size[0])
                .filter(|&x| pixels[y as usize][x as usize] != 0)
                .collect();
            assert_eq!(ink, expected, "0x2504 {size:?}");
        }
        // Quadruple dashes fit one fewer dash at narrow widths.
        for (size, expected) in [
            ([3, 3], &[0, 1, 2][..]),
            ([7, 13], &[0, 1, 2, 3, 4, 5, 6][..]),
            ([8, 16], &[0, 2, 4, 6][..]),
            ([9, 17], &[0, 1, 3, 5, 7][..]),
        ] {
            let pixels = rasterize(0x2508, size, 1);
            let y = (size[1] - 1) / 2;
            let ink: Vec<_> = (0..size[0])
                .filter(|&x| pixels[y as usize][x as usize] != 0)
                .collect();
            assert_eq!(ink, expected, "0x2508 {size:?}");
        }
        // Vertical triple dashes keep a full gap at the bottom for tiling.
        for (size, expected) in [
            ([3, 3], &[0, 1, 2][..]),
            ([7, 13], &[0, 1, 2, 5, 6, 9, 10][..]),
            ([8, 16], &[0, 1, 2, 3, 6, 7, 8, 11, 12, 13][..]),
            ([9, 17], &[0, 1, 2, 3, 6, 7, 8, 9, 12, 13, 14][..]),
        ] {
            let pixels = rasterize(0x2506, size, 1);
            let x = (size[0] - 1) / 2;
            let ink: Vec<_> = (0..size[1])
                .filter(|&y| pixels[y as usize][x as usize] != 0)
                .collect();
            assert_eq!(ink, expected, "0x2506 {size:?}");
        }
        // Heavy dashes use twice the base thickness.
        let pixels = rasterize(0x2505, [9, 17], 1);
        let rows: Vec<_> = (0..17).filter(|&y| pixels[y][0] != 0).collect();
        assert_eq!(rows, [7, 8]);
    }

    #[test]
    fn diagonal_masks_cover_both_connected_edges() {
        for size in [[8, 16], [9, 17]] {
            let [width, height] = size;
            let ink = |mask: &crate::font::RasterizedGlyph, x: u32, y: u32| {
                mask.data[(y * width + x) as usize] != 0
            };
            for (codepoint, corners) in [
                (0x2571, [(width - 1, 0), (0, height - 1)]),
                (0x2572, [(0, 0), (width - 1, height - 1)]),
            ] {
                let mask = diagonal(codepoint, size, 1);
                for (x, y) in corners {
                    let found = (x.saturating_sub(1)..=(x + 1).min(width - 1))
                        .flat_map(|x| {
                            (y.saturating_sub(1)..=(y + 1).min(height - 1)).map(move |y| (x, y))
                        })
                        .any(|(x, y)| ink(&mask, x, y));
                    assert!(found, "{codepoint:#X} misses ({x}, {y})");
                }
                for y in 0..height {
                    assert!(
                        (0..width).any(|x| ink(&mask, x, y)),
                        "{codepoint:#X} skips row {y}"
                    );
                }
            }
            let mask = diagonal(0x2573, size, 1);
            for (x, y) in [
                (0, 0),
                (width - 1, 0),
                (0, height - 1),
                (width - 1, height - 1),
            ] {
                let found = (x.saturating_sub(1)..=(x + 1).min(width - 1))
                    .flat_map(|x| {
                        (y.saturating_sub(1)..=(y + 1).min(height - 1)).map(move |y| (x, y))
                    })
                    .any(|(x, y)| ink(&mask, x, y));
                assert!(found, "cross misses ({x}, {y})");
            }
        }
    }
}
