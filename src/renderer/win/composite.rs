//! In-window backdrop and isolated layer composition.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::renderer::{ShellPanel, SurfaceRect};

use super::shell::{CONSTANT_COUNT, Pipeline, constants, create_pipeline};
use super::transition_resource;

/// Shared scratch surfaces. Command lists on the same queue use them in
/// submission order, and their descriptors stay immutable until swap-chain resize.
pub(super) struct Compositor {
    pipeline: Pipeline,
    below: ID3D12Resource,
    layer: ID3D12Resource,
    views: ID3D12DescriptorHeap,
    layer_target: ID3D12DescriptorHeap,
    viewport: D3D12_VIEWPORT,
}

impl Compositor {
    pub(super) fn new(device: &ID3D12Device, width: u32, height: u32) -> Result<Self> {
        let below = texture(device, width, height, D3D12_RESOURCE_FLAG_NONE)?;
        let layer = texture(
            device,
            width,
            height,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        )?;
        let views: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .context("failed to create layer shader views")?;
        let layer_target: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
        }
        .context("failed to create the isolated layer render-target view")?;
        unsafe {
            let mut handle = views.GetCPUDescriptorHandleForHeapStart();
            device.CreateShaderResourceView(&below, None, handle);
            handle.ptr += device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            device.CreateShaderResourceView(&layer, None, handle);
            device.CreateRenderTargetView(
                &layer,
                None,
                layer_target.GetCPUDescriptorHandleForHeapStart(),
            );
        }
        Ok(Self {
            pipeline: create_pipeline(device, true)?,
            below,
            layer,
            views,
            layer_target,
            viewport: D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            },
        })
    }

    /// Select a blank isolated layer. Cell fills can replace its background
    /// before any alpha blending with lower layers occurs.
    pub(super) fn begin_layer(
        &self,
        list: &ID3D12GraphicsCommandList,
        rect: SurfaceRect,
        clear: [f32; 4],
    ) {
        transition_resource(
            list,
            &self.layer,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );
        unsafe {
            let target = self.layer_target.GetCPUDescriptorHandleForHeapStart();
            list.OMSetRenderTargets(1, Some(&target), false, None);
            list.ClearRenderTargetView(target, &clear, Some(&[self.clip(rect)]));
        }
    }

    /// Composite the isolated layer, or only the backdrop for a shell panel.
    /// The source is the current render target, including earlier overlays.
    pub(super) fn draw(
        &self,
        list: &ID3D12GraphicsCommandList,
        target: &ID3D12Resource,
        target_view: D3D12_CPU_DESCRIPTOR_HANDLE,
        panel: &ShellPanel,
        isolated: bool,
    ) {
        if isolated {
            transition_resource(
                list,
                &self.layer,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
        }
        let clip = self.clip(panel.rect);
        if clip.left >= clip.right || clip.top >= clip.bottom {
            return;
        }
        let radius = panel.backdrop_blur.clamp(0.0, 64.0);
        // Bilinear taps can read one pixel beyond the kernel radius.
        let margin = radius.ceil() as u32 + 1;
        let left = (clip.left as u32).saturating_sub(margin);
        let top = (clip.top as u32).saturating_sub(margin);
        let region = D3D12_BOX {
            left,
            top,
            front: 0,
            right: (clip.right as u32 + margin).min(self.viewport.Width as u32),
            bottom: (clip.bottom as u32 + margin).min(self.viewport.Height as u32),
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

        let mut values = constants(
            panel,
            [2.0 / self.viewport.Width, -2.0 / self.viewport.Height],
        );
        // The compositor variant uses the shell geometry constants, but
        // substitutes blur radius and a foreground-source flag for material data.
        values[11] = radius;
        values[15] = f32::from(u8::from(isolated));
        unsafe {
            list.OMSetRenderTargets(1, Some(&target_view), false, None);
            list.SetGraphicsRootSignature(&self.pipeline.root_signature);
            list.SetPipelineState(&self.pipeline.pipeline_state);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootDescriptorTable(1, self.views.GetGPUDescriptorHandleForHeapStart());
            list.SetGraphicsRoot32BitConstants(0, CONSTANT_COUNT, values.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[self.viewport]);
            list.RSSetScissorRects(&[clip]);
            list.DrawInstanced(6, 1, 0, 0);
        }
    }

    fn clip(&self, rect: SurfaceRect) -> RECT {
        let width = self.viewport.Width as u32;
        let height = self.viewport.Height as u32;
        RECT {
            left: rect.x.min(width) as i32,
            top: rect.y.min(height) as i32,
            right: rect.x.saturating_add(rect.width).min(width) as i32,
            bottom: rect.y.saturating_add(rect.height).min(height) as i32,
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
