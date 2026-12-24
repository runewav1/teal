//! In-window backdrop and isolated layer composition.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::renderer::{BackdropBlur, SurfaceRect, effects::RoundedMask};

use super::quad::{
    CONSTANT_COUNT, FILTER_CONSTANT_COUNT, Pipeline, Shader, create_pipeline, mask_constants,
    scissor,
};
use super::transition_resource;

/// Shared scratch surfaces. Command lists on the same queue use them in
/// submission order. Wait for all frames before replacing an existing view.
pub(super) struct Compositor {
    below: ID3D12Resource,
    isolated: Option<RenderTexture>,
    blur: Option<BlurScratch>,
    views: ID3D12DescriptorHeap,
    view_stride: u64,
    surface: SurfaceRect,
    viewport: D3D12_VIEWPORT,
}

struct RenderTexture {
    texture: ID3D12Resource,
    target: ID3D12DescriptorHeap,
}

struct BlurScratch {
    filtered: RenderTexture,
    horizontal: RenderTexture,
    surface: SurfaceRect,
}

struct BlurPasses {
    scale: u32,
    bounds: SurfaceRect,
    kernel: BlurKernel,
    output: SurfaceRect,
    horizontal: SurfaceRect,
    input: SurfaceRect,
}

impl BlurPasses {
    fn new(visible: SurfaceRect, surface: SurfaceRect, radius: f32) -> Self {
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

    fn copy_region(&self, surface: SurfaceRect) -> SurfaceRect {
        SurfaceRect {
            x: self.input.x * self.scale,
            y: self.input.y * self.scale,
            width: self.input.width * self.scale,
            height: self.input.height * self.scale,
        }
        .intersection(surface)
    }
}

struct BlurKernel {
    radius: u32,
    center: f32,
    count: usize,
    pairs: [f32; 16],
}

impl BlurKernel {
    fn new(radius: f32) -> Self {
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

pub(super) fn blur_scale(radius: f32) -> u32 {
    if radius > 24.0 {
        4
    } else if radius > 8.0 {
        2
    } else {
        1
    }
}

pub(super) struct CompositeEffect {
    pub mask: RoundedMask,
    pub blur: BackdropBlur,
    /// `Some` composites the isolated foreground, optionally with a premultiplied dim color.
    pub layer_dim: Option<[f32; 4]>,
    pub layer_opacity: f32,
    pub clear: Option<[f32; 4]>,
    pub border: [f32; 4],
    pub border_widths: [f32; 4],
}

impl Compositor {
    pub(super) fn new(
        device: &ID3D12Device,
        width: u32,
        height: u32,
        min_blur_scale: Option<u32>,
    ) -> Result<Self> {
        let below = texture(device, width, height, D3D12_RESOURCE_FLAG_NONE)?;
        let blur = min_blur_scale
            .map(|scale| {
                let surface = scaled(full_surface(width, height), scale);
                Ok::<_, anyhow::Error>(BlurScratch {
                    filtered: RenderTexture::new(device, surface)?,
                    horizontal: RenderTexture::new(device, surface)?,
                    surface,
                })
            })
            .transpose()?;
        let views: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: if blur.is_some() { 4 } else { 3 },
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .context("failed to create layer shader views")?;
        let compositor = Self {
            below,
            isolated: None,
            blur,
            views,
            view_stride: u64::from(unsafe {
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            }),
            surface: full_surface(width, height),
            viewport: D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            },
        };
        compositor.write_view(device, 0, &compositor.below);
        compositor.write_layer_view(device);
        if let Some(blur) = &compositor.blur {
            compositor.write_view(device, 2, &blur.filtered.texture);
            compositor.write_view(device, 3, &blur.horizontal.texture);
        } else {
            compositor.write_view(device, 2, &compositor.below);
        }
        Ok(compositor)
    }

    pub(super) fn create_pipeline(device: &ID3D12Device) -> Result<Pipeline> {
        create_pipeline(device, Shader::Composite)
    }

    pub(super) fn create_blur_pipeline(device: &ID3D12Device) -> Result<Pipeline> {
        create_pipeline(device, Shader::Blur)
    }

    pub(super) fn create_layer_pipeline(device: &ID3D12Device) -> Result<Pipeline> {
        create_pipeline(device, Shader::Layer)
    }

    pub(super) fn supports_blur(&self, scale: Option<u32>) -> bool {
        match (scale, &self.blur) {
            (None, _) => true,
            (Some(scale), Some(blur)) => {
                let needed = scaled(self.surface, scale);
                needed.width <= blur.surface.width && needed.height <= blur.surface.height
            }
            _ => false,
        }
    }

    pub(super) const fn has_isolated_layer(&self) -> bool {
        self.isolated.is_some()
    }

    pub(super) fn set_isolated_layer(&mut self, device: &ID3D12Device, needed: bool) -> Result<()> {
        self.isolated = needed
            .then(|| RenderTexture::new(device, self.surface))
            .transpose()?;
        self.write_layer_view(device);
        Ok(())
    }

    fn write_layer_view(&self, device: &ID3D12Device) {
        // The shader only samples the second view for isolated draws.
        let source = self
            .isolated
            .as_ref()
            .map_or(&self.below, |layer| &layer.texture);
        self.write_view(device, 1, source);
    }

    fn write_view(&self, device: &ID3D12Device, slot: u64, source: &ID3D12Resource) {
        unsafe {
            let mut handle = self.views.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += (slot * self.view_stride) as usize;
            device.CreateShaderResourceView(source, None, handle);
        }
    }

    fn view(&self, slot: u64) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        let mut handle = unsafe { self.views.GetGPUDescriptorHandleForHeapStart() };
        handle.ptr += slot * self.view_stride;
        handle
    }

    /// Select a blank isolated layer. Cell fills can replace its background
    /// before any alpha blending with lower layers occurs.
    pub(super) fn begin_layer(
        &self,
        list: &ID3D12GraphicsCommandList,
        rect: SurfaceRect,
        clear: [f32; 4],
    ) {
        let layer = self.isolated.as_ref().expect("isolated layer was prepared");
        transition_resource(
            list,
            &layer.texture,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        unsafe {
            let target = layer.target.GetCPUDescriptorHandleForHeapStart();
            list.OMSetRenderTargets(1, Some(&target), false, None);
            list.ClearRenderTargetView(
                target,
                &clear,
                Some(&[scissor(rect.intersection(self.surface))]),
            );
        }
    }

    /// Composite the isolated layer, or only the backdrop for a shell panel.
    /// The source is the current render target, including earlier overlays.
    pub(super) fn draw(
        &self,
        pipeline: &Pipeline,
        blur_pipeline: Option<&Pipeline>,
        list: &ID3D12GraphicsCommandList,
        target: &ID3D12Resource,
        target_view: D3D12_CPU_DESCRIPTOR_HANDLE,
        effect: CompositeEffect,
    ) {
        if effect.layer_dim.is_some() {
            let layer = self.isolated.as_ref().expect("isolated layer was prepared");
            transition_resource(
                list,
                &layer.texture,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
        }
        let visible = effect.mask.visible_in(self.surface);
        if visible.is_empty() {
            return;
        }
        let blur = effect
            .blur
            .enabled()
            .then(|| BlurPasses::new(visible, self.surface, effect.blur.radius()));
        if let Some(passes) = &blur {
            self.copy_backdrop(list, target, passes.copy_region(self.surface));
        } else if effect.clear.is_some() && effect.layer_opacity < 1.0 {
            // Crossfade a closing tile with the expanding sibling underneath.
            self.copy_backdrop(list, target, visible);
        }
        let mut values = mask_constants(
            effect.mask,
            [2.0 / self.viewport.Width, -2.0 / self.viewport.Height],
        );
        if let Some(passes) = blur {
            let scratch = self.blur.as_ref().expect("blur was prepared");
            self.filter_backdrop(
                list,
                scratch,
                blur_pipeline.expect("blur pipeline was prepared"),
                &passes,
            );
            values[10] = effect.blur.strength();
            values[11] = 1.0 / passes.scale as f32;
            values[14] = passes.bounds.width as f32 - 0.5;
            values[15] = passes.bounds.height as f32 - 0.5;
        }
        if let Some(dim) = effect.layer_dim {
            values[12] = 1.0;
            values[13] = effect.layer_opacity;
            values[16..20].copy_from_slice(&dim);
            values[24..28].copy_from_slice(&effect.border);
            values[28..32].copy_from_slice(&effect.border_widths);
            if let Some(clear) = effect.clear {
                values[12] = 2.0;
                values[20..24].copy_from_slice(&clear);
            }
        }
        unsafe {
            list.OMSetRenderTargets(1, Some(&target_view), false, None);
            list.SetGraphicsRootSignature(&pipeline.root_signature);
            list.SetPipelineState(&pipeline.pipeline_state);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootDescriptorTable(1, self.view(0));
            list.SetGraphicsRoot32BitConstants(0, CONSTANT_COUNT, values.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[self.viewport]);
            list.RSSetScissorRects(&[scissor(visible)]);
            list.DrawInstanced(6, 1, 0, 0);
        }
    }

    fn copy_backdrop(
        &self,
        list: &ID3D12GraphicsCommandList,
        target: &ID3D12Resource,
        copy: SurfaceRect,
    ) {
        let region = D3D12_BOX {
            left: copy.x,
            top: copy.y,
            front: 0,
            right: copy.x + copy.width,
            bottom: copy.y + copy.height,
            back: 1,
        };

        transition_resource(
            list,
            target,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        );
        transition_resource(
            list,
            &self.below,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let mut src = texture_location(target);
        let mut dst = texture_location(&self.below);
        unsafe {
            list.CopyTextureRegion(&dst, copy.x, copy.y, 0, &src, Some(&region));
            ManuallyDrop::drop(&mut src.pResource);
            ManuallyDrop::drop(&mut dst.pResource);
        }
        transition_resource(
            list,
            &self.below,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        );
        transition_resource(
            list,
            target,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
    }

    fn filter_backdrop(
        &self,
        list: &ID3D12GraphicsCommandList,
        scratch: &BlurScratch,
        pipeline: &Pipeline,
        passes: &BlurPasses,
    ) {
        let size = scratch.surface;
        let bounds = passes.bounds;
        let scale = passes.scale;
        let kernel = &passes.kernel;
        let position_scale = [2.0 / size.width as f32, -2.0 / size.height as f32];
        let viewport = D3D12_VIEWPORT {
            Width: size.width as f32,
            Height: size.height as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        unsafe {
            list.SetGraphicsRootSignature(&pipeline.root_signature);
            list.SetPipelineState(&pipeline.pipeline_state);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[viewport]);
        }
        let pass = |target: &RenderTexture, source, rect, data: [f32; 10]| {
            let base = mask_constants(RoundedMask::rectangle(rect), position_scale);
            let mut values = [0.0; FILTER_CONSTANT_COUNT as usize];
            values[..10].copy_from_slice(&base[..10]);
            values[10..20].copy_from_slice(&data);
            values[20..].copy_from_slice(&kernel.pairs);
            transition_resource(
                list,
                &target.texture,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            );
            unsafe {
                list.OMSetRenderTargets(
                    1,
                    Some(&target.target.GetCPUDescriptorHandleForHeapStart()),
                    false,
                    None,
                );
                list.SetGraphicsRootDescriptorTable(1, self.view(source));
                list.SetGraphicsRoot32BitConstants(
                    0,
                    FILTER_CONSTANT_COUNT,
                    values.as_ptr().cast(),
                    0,
                );
                list.RSSetScissorRects(&[scissor(rect)]);
                list.DrawInstanced(6, 1, 0, 0);
            }
            transition_resource(
                list,
                &target.texture,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
        };
        let source_constants =
            |size: SurfaceRect, bounds: SurfaceRect, axis: [f32; 2], downsample| {
                [
                    1.0 / size.width as f32,
                    1.0 / size.height as f32,
                    bounds.width as f32 - 0.5,
                    bounds.height as f32 - 0.5,
                    axis[0],
                    axis[1],
                    downsample,
                    kernel.center,
                    kernel.count as f32,
                    0.0,
                ]
            };
        if scale != 1 {
            pass(
                &scratch.filtered,
                0,
                passes.input,
                source_constants(self.surface, self.surface, [0.0, 0.0], scale as f32),
            );
        }
        let (source, source_size) = if scale == 1 {
            (0, self.surface)
        } else {
            (2, size)
        };
        pass(
            &scratch.horizontal,
            source,
            passes.horizontal,
            source_constants(source_size, bounds, [1.0, 0.0], 0.0),
        );
        pass(
            &scratch.filtered,
            3,
            passes.output,
            source_constants(size, bounds, [0.0, 1.0], 0.0),
        );
    }
}

impl RenderTexture {
    fn new(device: &ID3D12Device, surface: SurfaceRect) -> Result<Self> {
        let texture = texture(
            device,
            surface.width,
            surface.height,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        )?;
        let target: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
        }
        .context("failed to create the compositor render-target view")?;
        unsafe {
            device.CreateRenderTargetView(
                &texture,
                None,
                target.GetCPUDescriptorHandleForHeapStart(),
            )
        };
        Ok(Self { texture, target })
    }
}

fn full_surface(width: u32, height: u32) -> SurfaceRect {
    SurfaceRect {
        x: 0,
        y: 0,
        width,
        height,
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

fn texture(
    device: &ID3D12Device,
    width: u32,
    height: u32,
    flags: D3D12_RESOURCE_FLAGS,
) -> Result<ID3D12Resource> {
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: flags,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            None,
            &mut resource,
        )
    }
    .context("failed to allocate the compositor scratch texture")?;
    resource.context("missing compositor scratch texture")
}

fn texture_location(texture: &ID3D12Resource) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(texture.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilinear_pairs_preserve_the_weight_of_a_flat_backdrop() {
        for radius in [
            0.1,
            1.0,
            7.5,
            8.0,
            8.1,
            24.0,
            24.1,
            BackdropBlur::MAX_RADIUS,
        ] {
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

    #[test]
    fn quarter_resolution_blur_copies_partial_tiles_at_window_edges() {
        let surface = full_surface(101, 83);
        let visible = SurfaceRect {
            x: 87,
            y: 1,
            width: 14,
            height: 12,
        };
        let passes = BlurPasses::new(visible, surface, 32.0);
        assert_eq!(
            passes.output,
            SurfaceRect {
                x: 20,
                y: 0,
                width: 6,
                height: 5
            }
        );
        assert_eq!(
            passes.copy_region(surface),
            SurfaceRect {
                x: 48,
                y: 0,
                width: 53,
                height: 52
            }
        );
    }
}
