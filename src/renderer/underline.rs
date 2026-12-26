//! Pixel-aligned SGR 4:n strokes shared by the two renderers and OSC 66.
use crate::font::Metrics;
use crate::terminal::sgr::Underline;

/// A link without an explicit underline uses the single stroke. Anchor the
/// pattern to grid X so it continues through wide cells and color changes.
pub(super) fn draw(
    kind: Underline,
    metrics: &Metrics,
    [x, y]: [f32; 2],
    width: f32,
    scale: f32,
    mut rect: impl FnMut([f32; 2], [f32; 2]),
) {
    let height = (metrics.cell_height as f32 * scale).max(1.);
    let t = (metrics.underline_thickness as f32 * scale)
        .round()
        .clamp(1., height);
    let line = (metrics.underline_position as f32 * scale)
        .round()
        .min(height - t);
    match kind {
        Underline::None | Underline::Single => rect([x, y + line], [width, t]),
        Underline::Double if height >= 3. => {
            let t = t.min((height / 3.).floor());
            let top = line.min(height - 3. * t);
            rect([x, y + top], [width, t]);
            rect([x, y + top + 2. * t], [width, t]);
        }
        Underline::Double => rect([x, y + line], [width, t]),
        Underline::Dotted | Underline::Dashed | Underline::Curly => {
            // A one-pixel dot every other pixel looks almost solid at high DPI.
            let spacing = (metrics.cell_width as f32 * scale / 7.).round().max(t);
            let unit = if kind == Underline::Dashed {
                3. * spacing
            } else {
                spacing
            };
            let end = x + width;
            let mut left = x;
            let mut step = (x / unit).floor() as i64;
            while left < end {
                let right = ((step + 1) as f32 * unit).min(end);
                if kind == Underline::Curly {
                    let offset = [0., 1., 2., 1.][step.rem_euclid(4) as usize];
                    let top = line.min((height - 3. * t).max(0.));
                    rect(
                        [left, y + (top + offset * t).min(height - t)],
                        [right - left, t],
                    );
                } else if step % 2 == 0 {
                    rect([left, y + line], [right - left, t]);
                }
                step += 1;
                left = right;
            }
        }
    }
}

#[test]
fn patterns_continue_across_cells_and_stay_in_the_row() {
    let stack = crate::font::FontStack::load(None, 16.).unwrap();
    let mut metrics = *stack.metrics();
    metrics.underline_position = metrics.cell_height - 1;
    metrics.underline_thickness = 1;
    let pixels = |kind, split| {
        let mut ink = std::collections::BTreeSet::new();
        for x in (0..18).step_by(split) {
            draw(
                kind,
                &metrics,
                [x as f32, 0.],
                split as f32,
                1.,
                |[x, y], [w, h]| {
                    assert!(y >= 0. && y + h <= metrics.cell_height as f32);
                    for i in 0..w as usize {
                        ink.insert((x as usize + i, y as usize));
                    }
                },
            );
        }
        ink
    };
    let mut unique = std::collections::BTreeSet::new();
    for kind in [
        Underline::Single,
        Underline::Double,
        Underline::Curly,
        Underline::Dotted,
        Underline::Dashed,
    ] {
        let wide = pixels(kind, 18);
        assert_eq!(wide, pixels(kind, 9));
        assert!(!wide.is_empty() && unique.insert(wide));
    }
}
