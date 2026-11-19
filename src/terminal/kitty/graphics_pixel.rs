//! Pixel-buffer operations for the Kitty graphics protocol: format
//! conversion to RGBA, background fill, and rectangle composition.
//!
//! These are the primitives behind animation frame loading (`a=f`) and frame
//! composition (`a=c`).
//!
//! This is a port of `src/terminal/kitty/graphics_pixel.zig`.
//!
//! # Divergence from Ghostty
//!
//! Zig uses Wuffs for the RGB/gray swizzles and source-over blending. This
//! port does the same arithmetic with scalar loops. [`compose_canvas_rect`]
//! takes `src` as a slice; it must not alias `dst` (use raw pointers at the
//! call site if in-place composition is ever needed).

use super::graphics_command::{Background, CompositionMode, Format};

/// Convert pixel data in `format` to a freshly allocated RGBA buffer.
///
/// The input length must be a multiple of the format's bytes per pixel.
/// The input is not freed.
pub fn rgba_from_format(format: Format, data: &[u8]) -> Vec<u8> {
    match format {
        Format::Rgba => data.to_vec(),
        Format::Rgb => {
            let mut result = Vec::with_capacity(data.len() / 3 * 4);
            for rgb in data.chunks(3) {
                result.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            result
        }
        Format::Gray => {
            let mut result = Vec::with_capacity(data.len() * 4);
            for &gray in data {
                result.extend_from_slice(&[gray, gray, gray, 255]);
            }
            result
        }
        Format::GrayAlpha => {
            let mut result = Vec::with_capacity(data.len() / 2 * 4);
            for ga in data.chunks(2) {
                result.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            result
        }
        // PNG is decoded to RGBA during image loading.
        Format::Png => unreachable!("PNG is decoded before pixel conversion"),
    }
}

/// Fill an RGBA buffer with the given background color.
pub fn fill_background(data: &mut [u8], bg: Background) {
    let raw = bg.to_bits();
    if raw == 0 {
        data.fill(0);
        return;
    }

    for pixel in data.chunks_mut(4) {
        pixel[0] = bg.r;
        pixel[1] = bg.g;
        pixel[2] = bg.b;
        pixel[3] = bg.a;
    }
}

/// Compose an RGBA rectangle onto a canvas with its top-left at `(x, y)`.
///
/// Portions outside the canvas are silently clipped.
#[allow(clippy::too_many_arguments)]
pub fn compose_rect(
    dst: &mut [u8],
    dst_width: u32,
    dst_height: u32,
    src: &[u8],
    src_width: u32,
    src_height: u32,
    x: u32,
    y: u32,
    mode: CompositionMode,
) {
    if x >= dst_width || y >= dst_height {
        return;
    }

    let width = src_width.min(dst_width - x) as usize;
    let height = src_height.min(dst_height - y) as usize;
    for row in 0..height {
        let dst_off = (((y as usize + row) * dst_width as usize) + x as usize) * 4;
        let src_off = row * src_width as usize * 4;
        compose_row(
            &mut dst[dst_off..dst_off + width * 4],
            &src[src_off..src_off + width * 4],
            mode,
        );
    }
}

/// Compose a rectangle between two full-size RGBA canvases sharing the same
/// stride.
///
/// The caller validates that both rectangles are in bounds; `a=c` reports
/// out-of-bounds rectangles as errors rather than clipping.
#[allow(clippy::too_many_arguments)]
pub fn compose_canvas_rect(
    dst: &mut [u8],
    src: &[u8],
    canvas_width: u32,
    width: u32,
    height: u32,
    src_x: u32,
    src_y: u32,
    dst_x: u32,
    dst_y: u32,
    mode: CompositionMode,
) {
    for row in 0..height as usize {
        let dst_off = ((dst_y as usize + row) * canvas_width as usize + dst_x as usize) * 4;
        let src_off = ((src_y as usize + row) * canvas_width as usize + src_x as usize) * 4;
        compose_row(
            &mut dst[dst_off..dst_off + width as usize * 4],
            &src[src_off..src_off + width as usize * 4],
            mode,
        );
    }
}

fn compose_row(dst: &mut [u8], src: &[u8], mode: CompositionMode) {
    match mode {
        CompositionMode::Overwrite => dst.copy_from_slice(src),
        CompositionMode::AlphaBlend => {
            for (d, s) in dst.chunks_mut(4).zip(src.chunks(4)) {
                src_over(d, s);
            }
        }
    }
}

/// Porter-Duff source-over for non-premultiplied RGBA pixels.
fn src_over(dst: &mut [u8], src: &[u8]) {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return;
    }

    let da = u32::from(dst[3]);
    if sa == 255 || da == 0 {
        dst.copy_from_slice(src);
        return;
    }

    // out_a = sa + da * (255 - sa) / 255
    let out_a = sa + da * (255 - sa) / 255;

    // out_c = (src_c * sa + dst_c * da * (255 - sa) / 255) / out_a
    for channel in 0..3 {
        let sc = u32::from(src[channel]);
        let dc = u32::from(dst[channel]);
        let contribution = dc * da * (255 - sa) / 255;
        dst[channel] = ((sc * sa + contribution) / out_a) as u8;
    }
    dst[3] = out_a as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_conversion() {
        assert_eq!(
            vec![1, 2, 3, 255, 4, 5, 6, 255],
            rgba_from_format(Format::Rgb, &[1, 2, 3, 4, 5, 6])
        );
        assert_eq!(
            vec![7, 7, 7, 255, 8, 8, 8, 255],
            rgba_from_format(Format::Gray, &[7, 8])
        );
        assert_eq!(
            vec![7, 7, 7, 100, 8, 8, 8, 200],
            rgba_from_format(Format::GrayAlpha, &[7, 100, 8, 200])
        );
        assert_eq!(
            vec![1, 2, 3, 4],
            rgba_from_format(Format::Rgba, &[1, 2, 3, 4])
        );
    }

    #[test]
    fn fill_background_test() {
        let mut buf = [0u8; 8];
        fill_background(
            &mut buf,
            Background {
                r: 1,
                g: 2,
                b: 3,
                a: 4,
            },
        );
        assert_eq!([1, 2, 3, 4, 1, 2, 3, 4], buf);

        fill_background(&mut buf, Background::default());
        assert_eq!([0u8; 8], buf);
    }

    #[test]
    fn compose_rect_overwrite_with_clipping() {
        let mut dst = [0u8; 16];
        let src = [1, 2, 3, 4, 5, 6, 7, 8];
        compose_rect(&mut dst, 2, 2, &src, 2, 1, 1, 1, CompositionMode::Overwrite);

        let mut expect = [0u8; 16];
        expect[12..16].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(expect, dst);
    }

    #[test]
    fn compose_rect_entirely_out_of_bounds() {
        let mut dst = [9u8; 16];
        let src = [1u8; 4];
        compose_rect(&mut dst, 2, 2, &src, 1, 1, 2, 0, CompositionMode::Overwrite);
        compose_rect(&mut dst, 2, 2, &src, 1, 1, 0, 2, CompositionMode::Overwrite);
        assert_eq!([9u8; 16], dst);
    }

    #[test]
    fn alpha_blend_source_over_semantics() {
        // Opaque source overwrites exactly.
        let mut dst = [10, 20, 30, 40];
        compose_rect(
            &mut dst,
            1,
            1,
            &[100, 110, 120, 255],
            1,
            1,
            0,
            0,
            CompositionMode::AlphaBlend,
        );
        assert_eq!([100, 110, 120, 255], dst);

        // Fully transparent source leaves the destination untouched.
        let mut dst = [10, 20, 30, 40];
        compose_rect(
            &mut dst,
            1,
            1,
            &[100, 110, 120, 0],
            1,
            1,
            0,
            0,
            CompositionMode::AlphaBlend,
        );
        assert_eq!([10, 20, 30, 40], dst);

        // 50% source over opaque destination.
        let mut dst = [0, 0, 0, 255];
        compose_rect(
            &mut dst,
            1,
            1,
            &[255, 255, 255, 128],
            1,
            1,
            0,
            0,
            CompositionMode::AlphaBlend,
        );
        assert_eq!(255, dst[3]);
        assert_eq!(128, dst[0]);

        // Blending over a transparent destination yields the source exactly.
        let mut dst = [0, 0, 0, 0];
        compose_rect(
            &mut dst,
            1,
            1,
            &[200, 100, 50, 128],
            1,
            1,
            0,
            0,
            CompositionMode::AlphaBlend,
        );
        assert_eq!([200, 100, 50, 128], dst);
    }

    #[test]
    fn compose_canvas_rect_test() {
        // 3x1 canvas: copy the pixel at x=0 onto x=2.
        let mut canvas = [1u8, 2, 3, 4, 0, 0, 0, 0, 9, 9, 9, 9];
        let src = canvas;
        compose_canvas_rect(
            &mut canvas,
            &src,
            3,
            1,
            1,
            0,
            0,
            2,
            0,
            CompositionMode::Overwrite,
        );
        assert_eq!([1, 2, 3, 4, 0, 0, 0, 0, 1, 2, 3, 4], canvas);
    }
}
