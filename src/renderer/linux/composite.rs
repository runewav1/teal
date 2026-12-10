//! CPU planning for the Linux compositor's backdrop blur.
//!
//! The GPU passes live in [`super::vulkan`]; this mirrors the DX12 compositor's
//! blur scale, kernel, and pass bounds so both backends filter the same region.

use crate::renderer::SurfaceRect;

pub(super) fn blur_scale(radius: f32) -> u32 {
    if radius > 24.0 {
        4
    } else if radius > 8.0 {
        2
    } else {
        1
    }
}

pub(super) struct BlurKernel {
    pub(super) radius: u32,
    pub(super) center: f32,
    pub(super) count: usize,
    pub(super) pairs: [f32; 16],
}

impl BlurKernel {
    pub(super) fn new(radius: f32) -> Self {
        let support = radius.ceil() as u32;
        // Truncate at roughly 2.5 sigma, with a smooth falloff at the last tap.
        let sigma = radius / 2.5;
        let weight = |offset: u32| {
            let x = offset as f32 / sigma;
            (-0.5 * x * x).exp() * (radius + 1.0 - offset as f32).clamp(0.0, 1.0)
        };
        let mut kernel = Self {
            radius: support,
            center: 1.0,
            count: 0,
            pairs: [0.0; 16],
        };
        let mut total = 1.0;
        for first in (1..=support).step_by(2) {
            let a = weight(first);
            let b = if first < support {
                weight(first + 1)
            } else {
                0.0
            };
            let sum = a + b;
            if sum == 0.0 {
                break;
            }
            kernel.pairs[2 * kernel.count] = first as f32 + b / sum;
            kernel.pairs[2 * kernel.count + 1] = sum;
            kernel.count += 1;
            total += 2.0 * sum;
        }
        kernel.center /= total;
        for weight in kernel.pairs.iter_mut().skip(1).step_by(2) {
            *weight /= total;
        }
        kernel
    }
}

/// Scaled regions touched by the three separable blur passes.
pub(super) struct BlurPasses {
    pub(super) scale: u32,
    pub(super) bounds: SurfaceRect,
    pub(super) kernel: BlurKernel,
    pub(super) output: SurfaceRect,
    pub(super) horizontal: SurfaceRect,
    pub(super) input: SurfaceRect,
}

impl BlurPasses {
    pub(super) fn new(visible: SurfaceRect, surface: SurfaceRect, radius: f32) -> Self {
        let scale = blur_scale(radius);
        let bounds = scaled(surface, scale);
        let kernel = BlurKernel::new(radius / scale as f32);
        // Include the neighboring low-resolution texels used by upsampling.
        let border = u32::from(scale != 1);
        let output = expand(scaled(visible, scale), border, border, bounds);
        let horizontal = expand(output, 0, kernel.radius, bounds);
        let input = expand(horizontal, kernel.radius, 0, bounds);
        Self {
            scale,
            bounds,
            kernel,
            output,
            horizontal,
            input,
        }
    }
}

fn scaled(rect: SurfaceRect, scale: u32) -> SurfaceRect {
    let x = rect.x / scale;
    let y = rect.y / scale;
    SurfaceRect {
        x,
        y,
        width: (rect.x + rect.width).div_ceil(scale) - x,
        height: (rect.y + rect.height).div_ceil(scale) - y,
    }
}

fn expand(rect: SurfaceRect, dx: u32, dy: u32, bounds: SurfaceRect) -> SurfaceRect {
    let x = rect.x.saturating_sub(dx);
    let y = rect.y.saturating_sub(dy);
    SurfaceRect {
        x,
        y,
        width: (rect.x + rect.width + dx).min(bounds.width) - x,
        height: (rect.y + rect.height + dy).min(bounds.height) - y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilinear_pairs_preserve_the_weight_of_a_flat_backdrop() {
        for radius in [0.1, 1.0, 7.5, 8.0, 8.1, 24.0, 24.1, 64.0] {
            let kernel = BlurKernel::new(radius / blur_scale(radius) as f32);
            let mut total = kernel.center;
            let (pairs, _) = kernel.pairs.as_chunks::<2>();
            for &[offset, weight] in pairs.iter().take(kernel.count) {
                assert!((1.0..=kernel.radius as f32).contains(&offset));
                assert!(weight > 0.0);
                total += 2.0 * weight;
            }
            assert!((total - 1.0).abs() < 1e-6);
        }
    }
}
