//! In-window backdrop and isolated layer composition.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::renderer::{BackdropBlur, SurfaceRect, effects::RoundedMask};

use super::shell::{CONSTANT_COUNT, Pipeline, create_pipeline, mask_constants, scissor};
use super::transition_resource;

/// Shared scratch surfaces. Command lists on the same queue use them in
/// submission order. Wait for all frames before replacing an existing view.
pub(super) struct Compositor {
    below: ID3D12Resource,
    isolated: Option<IsolatedLayer>,
    views: ID3D12DescriptorHeap,
    surface: SurfaceRect,
    viewport: D3D12_VIEWPORT,
}

struct IsolatedLayer {
    texture: ID3D12Resource,
    target: ID3D12DescriptorHeap,
}

pub(super) struct CompositeEffect {
    pub mask: RoundedMask,
    pub blur: BackdropBlur,
    /// `Some` composites the isolated foreground, optionally with a premultiplied dim color.
    pub layer_dim: Option<[f32; 4]>,
}

impl Compositor {
    pub(super) fn new(device: &ID3D12Device, width: u32, height: u32) -> Result<Self> {
        let below = texture(device, width, height, D3D12_RESOURCE_FLAG_NONE)?;
        let views: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .context("failed to create layer shader views")?;
        unsafe {
            device.CreateShaderResourceView(
                &below,
                None,
                views.GetCPUDescriptorHandleForHeapStart(),
            );
        }
        let compositor = Self {
            below,
            isolated: None,
            views,
            surface: SurfaceRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            viewport: D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            },
        };
        compositor.write_layer_view(device);
        Ok(compositor)
    }

    pub(super) fn create_pipeline(device: &ID3D12Device) -> Result<Pipeline> {
        create_pipeline(device, true)
    }

    pub(super) const fn has_isolated_layer(&self) -> bool {
        self.isolated.is_some()
    }

    pub(super) fn set_isolated_layer(&mut self, device: &ID3D12Device, needed: bool) -> Result<()> {
        self.isolated = if needed {
            let texture = texture(
                device,
                self.surface.width,
                self.surface.height,
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            )?;
            let target: ID3D12DescriptorHeap = unsafe {
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
            }
            .context("failed to create the isolated layer render-target view")?;
            unsafe {
                device.CreateRenderTargetView(
                    &texture,
                    None,
                    target.GetCPUDescriptorHandleForHeapStart(),
                )
            };
            Some(IsolatedLayer { texture, target })
        } else {
            None
        };
        self.write_layer_view(device);
        Ok(())
    }

    fn write_layer_view(&self, device: &ID3D12Device) {
        // The shader only samples the second view for isolated draws.
        let source = self
            .isolated
            .as_ref()
            .map_or(&self.below, |layer| &layer.texture);
        unsafe {
            let mut handle = self.views.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            device.CreateShaderResourceView(source, None, handle);
        }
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
        // Bilinear taps can read one pixel beyond the kernel radius.
        let margin = if effect.blur.enabled() {
            effect.blur.radius().ceil() as u32 + 1
        } else {
            0
        };
        let left = visible.x.saturating_sub(margin);
        let top = visible.y.saturating_sub(margin);
        let region = D3D12_BOX {
            left,
            top,
            front: 0,
            right: (visible.x + visible.width + margin).min(self.surface.width),
            bottom: (visible.y + visible.height + margin).min(self.surface.height),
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
            list.CopyTextureRegion(&dst, left, top, 0, &src, Some(&region));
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

        let mut values = mask_constants(
            effect.mask,
            [2.0 / self.viewport.Width, -2.0 / self.viewport.Height],
        );
        values[10] = effect.blur.strength();
        values[11] = effect.blur.radius();
        if let Some(dim) = effect.layer_dim {
            values[12] = 1.0;
            values[16..20].copy_from_slice(&dim);
        }
        unsafe {
            list.OMSetRenderTargets(1, Some(&target_view), false, None);
            list.SetGraphicsRootSignature(&pipeline.root_signature);
            list.SetPipelineState(&pipeline.pipeline_state);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootDescriptorTable(1, self.views.GetGPUDescriptorHandleForHeapStart());
            list.SetGraphicsRoot32BitConstants(0, CONSTANT_COUNT, values.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[self.viewport]);
            list.RSSetScissorRects(&[scissor(visible)]);
            list.DrawInstanced(6, 1, 0, 0);
        }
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
