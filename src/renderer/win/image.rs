//! DX12 textures and draw passes for terminal images.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::renderer::SurfaceRect;
use crate::terminal::kitty::{graphics_command::Format, graphics_pixel::rgba_from_format};
use crate::terminal::render::{ImageLayer, ImagePixels, ImagePlacement, RenderState};

use super::quad::{IMAGE_CONSTANT_COUNT as CONSTANT_COUNT, Pipeline, Shader, create_pipeline};
use super::text::create_upload_buffer;
use super::transition_resource;

#[derive(Clone)]
struct FrameTexture {
    resource: ID3D12Resource,
    slot: u64,
}

/// Each back buffer owns its descriptors and holds the resources they point
/// to until its submission completes.
#[derive(Default)]
pub(super) struct FrameImages {
    heap: Option<ID3D12DescriptorHeap>,
    textures: HashMap<u64, FrameTexture>,
    uploads: Vec<ID3D12Resource>,
}

impl FrameImages {
    pub(super) fn release_resources(&mut self) {
        self.textures.clear();
        self.uploads.clear();
    }
}

#[derive(Default)]
pub(super) struct ImagePipeline {
    pipeline: Option<Pipeline>,
    /// Only populated after submission: a failed recording must never cache
    /// a texture whose copy and transition did not reach the queue.
    resident: HashMap<u64, FrameTexture>,
    descriptor_stride: u64,
}

impl ImagePipeline {
    pub(super) fn prepare<'a>(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        frame: &mut FrameImages,
        sources: impl Iterator<Item = (u64, &'a ImagePixels)>,
    ) -> Result<()> {
        let sources: HashMap<_, _> = sources.collect();
        if sources.is_empty() {
            return Ok(());
        }
        if self.pipeline.is_none() {
            self.pipeline = Some(create_pipeline(device, Shader::Image)?);
            self.descriptor_stride = u64::from(unsafe {
                device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            });
        }
        let count = u32::try_from(sources.len()).context("too many terminal image textures")?;
        if frame
            .heap
            .as_ref()
            .is_none_or(|heap| unsafe { heap.GetDesc().NumDescriptors < count })
        {
            frame.heap = Some(
                unsafe {
                    device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count.next_power_of_two(),
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
                }
                .context("failed to create the terminal image descriptor heap")?,
            );
        }
        let heap = frame.heap.as_ref().expect("image descriptor heap is ready");
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        for (slot, (generation, pixels)) in sources.into_iter().enumerate() {
            let resource = if let Some(texture) = self.resident.get(&generation) {
                texture.resource.clone()
            } else {
                let (texture, upload) = upload_texture(device, list, pixels)?;
                frame.uploads.push(upload);
                texture
            };
            let slot = slot as u64;
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (slot * self.descriptor_stride) as usize,
            };
            unsafe { device.CreateShaderResourceView(&resource, None, handle) };
            frame
                .textures
                .insert(generation, FrameTexture { resource, slot });
        }
        Ok(())
    }

    pub(super) fn submitted(&mut self, frame: &FrameImages) {
        self.resident.clone_from(&frame.textures);
    }

    pub(super) fn draw(
        &self,
        list: &ID3D12GraphicsCommandList,
        frame: &FrameImages,
        draws: &ImageDraws,
        layer: ImageLayer,
    ) {
        let (Some(pipeline), Some(heap)) = (&self.pipeline, &frame.heap) else {
            return;
        };
        let mut quads = draws
            .quads
            .iter()
            .filter(|quad| quad.layer == layer)
            .peekable();
        if quads.peek().is_none() {
            return;
        }
        let start = unsafe { heap.GetGPUDescriptorHandleForHeapStart() };
        unsafe {
            list.SetGraphicsRootSignature(&pipeline.root_signature);
            list.SetPipelineState(&pipeline.pipeline_state);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[draws.viewport]);
            list.RSSetScissorRects(&[draws.clip]);
        }
        for quad in quads {
            let Some(texture) = frame.textures.get(&quad.generation) else {
                continue;
            };
            let handle = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + texture.slot * self.descriptor_stride,
            };
            unsafe {
                if let Some(clip) = quad.tile_clip {
                    list.RSSetScissorRects(&[clip]);
                }
                list.SetGraphicsRoot32BitConstants(
                    0,
                    CONSTANT_COUNT,
                    quad.constants.as_ptr().cast(),
                    0,
                );
                list.SetGraphicsRootDescriptorTable(1, handle);
                list.DrawInstanced(6, 1, 0, 0);
            }
        }
        if draws
            .quads
            .first()
            .is_some_and(|quad| quad.tile_clip.is_some())
        {
            unsafe { list.RSSetScissorRects(&[draws.clip]) };
        }
    }
}

struct ImageQuad {
    tile_clip: Option<RECT>,
    generation: u64,
    layer: ImageLayer,
    constants: [f32; CONSTANT_COUNT as usize],
}

pub(super) struct ImageDraws {
    clip: RECT,
    viewport: D3D12_VIEWPORT,
    quads: Vec<ImageQuad>,
}

impl ImageDraws {
    pub(super) fn viewer(image: crate::renderer::ViewerImage<'_>, surface: SurfaceRect) -> Self {
        let viewport = D3D12_VIEWPORT {
            Width: surface.width as f32,
            Height: surface.height as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let quads = image
            .visible()
            .map(|(tile, dst, clip)| {
                let width = tile.pixels.width as f32;
                let height = tile.pixels.height as f32;
                let mut constants = [0.0; CONSTANT_COUNT as usize];
                constants[..4].copy_from_slice(&dst);
                constants[6..12].copy_from_slice(&[
                    width,
                    height,
                    2.0 / viewport.Width,
                    -2.0 / viewport.Height,
                    1.0 / width,
                    1.0 / height,
                ]);
                ImageQuad {
                    tile_clip: Some(super::quad::scissor(clip)),
                    generation: tile.generation,
                    layer: ImageLayer::BelowText,
                    constants,
                }
            })
            .collect();
        Self {
            clip: super::quad::scissor(image.clip),
            viewport,
            quads,
        }
    }

    pub(super) fn new(
        state: &RenderState,
        surface: SurfaceRect,
        mut clip: RECT,
        grid_origin: [f32; 2],
        scale: f32,
        cell: [f32; 2],
        scroll_offset: f32,
    ) -> Self {
        // The text scissor can include leftover space beyond the last cell.
        // Clip images to the grid as well, including during pane/font motion.
        clip.right = clip
            .right
            .min((grid_origin[0] + f32::from(state.cols) * cell[0] * scale).ceil() as i32);
        clip.bottom = clip
            .bottom
            .min((grid_origin[1] + f32::from(state.rows) * cell[1] * scale).ceil() as i32);
        let origin = [grid_origin[0], grid_origin[1] - scroll_offset];
        let viewport = D3D12_VIEWPORT {
            Width: surface.width as f32,
            Height: surface.height as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let mut quads = Vec::new();
        if clip.left < clip.right && clip.top < clip.bottom && !state.image_pixels().is_empty() {
            let mut placements: Vec<_> = state.image_placement_iterator().collect();
            // The three layers are monotonic in z. Within each layer, draw
            // in increasing z, with image ID as the Kitty tie-breaker.
            placements.sort_by_key(|p| (p.z, p.image_id, p.protocol.kitty().placement_id));
            for placement in placements {
                let Some(pixels) = state.image_pixels().get(&placement.image_generation) else {
                    continue;
                };
                if let Some(constants) =
                    quad_constants(placement, pixels, viewport, clip, origin, scale, cell)
                {
                    quads.push(ImageQuad {
                        tile_clip: None,
                        generation: placement.image_generation,
                        layer: placement.layer,
                        constants,
                    });
                }
            }
        }
        Self {
            clip,
            viewport,
            quads,
        }
    }
}

fn quad_constants(
    p: ImagePlacement,
    pixels: &ImagePixels,
    viewport: D3D12_VIEWPORT,
    clip: RECT,
    origin: [f32; 2],
    scale: f32,
    cell: [f32; 2],
) -> Option<[f32; CONSTANT_COUNT as usize]> {
    let x = origin[0] + (p.x as f32 * cell[0] + p.offset_x as f32) * scale;
    let y = origin[1] + (p.y as f32 * cell[1] + p.offset_y as f32) * scale;
    let width = p.width as f32 * scale;
    let height = p.height as f32 * scale;
    if width <= 0.0
        || height <= 0.0
        || x + width <= clip.left as f32
        || y + height <= clip.top as f32
        || x >= clip.right as f32
        || y >= clip.bottom as f32
        || p.source_width == 0
        || p.source_height == 0
    {
        return None;
    }
    let mut constants = [0.0; CONSTANT_COUNT as usize];
    constants[..12].copy_from_slice(&[
        x,
        y,
        width,
        height,
        p.source_x as f32,
        p.source_y as f32,
        p.source_width as f32,
        p.source_height as f32,
        2.0 / viewport.Width,
        -2.0 / viewport.Height,
        1.0 / pixels.width as f32,
        1.0 / pixels.height as f32,
    ]);
    Some(constants)
}

fn upload_texture(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    pixels: &ImagePixels,
) -> Result<(ID3D12Resource, ID3D12Resource)> {
    let format = DXGI_FORMAT_R8G8B8A8_UNORM;
    let row_bytes = pixels.width * 4;
    let row_pitch = row_bytes.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT);
    let channels = match pixels.format {
        Format::Rgba => 4,
        Format::Rgb => 3,
        Format::GrayAlpha => 2,
        Format::Gray => 1,
        Format::Png => anyhow::bail!("expected decoded terminal image pixels"),
    };
    ensure!(
        pixels.width != 0
            && pixels.height != 0
            && pixels.data.len() == pixels.width as usize * pixels.height as usize * channels,
        "invalid terminal image dimensions or pixel length",
    );
    let converted;
    let rgba: &[u8] = if pixels.format == Format::Rgba {
        &pixels.data
    } else {
        converted = rgba_from_format(pixels.format, &pixels.data);
        &converted
    };
    let mut texture = None;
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
                Width: u64::from(pixels.width),
                Height: pixels.height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut texture,
        )
    }
    .context("failed to create a terminal image texture")?;
    let texture: ID3D12Resource =
        texture.context("terminal image texture creation returned no resource")?;
    let upload = create_upload_buffer(device, u64::from(row_pitch) * u64::from(pixels.height))?;
    let mut mapped = std::ptr::null_mut();
    unsafe {
        upload.Map(
            0,
            Some(&D3D12_RANGE { Begin: 0, End: 0 }),
            Some(&mut mapped),
        )
    }
    .context("failed to map a terminal image upload buffer")?;
    for (row, src) in rgba.chunks_exact(row_bytes as usize).enumerate() {
        let dst = unsafe { mapped.cast::<u8>().add(row * row_pitch as usize) };
        // Filter already-premultiplied pixels so transparent texels do not
        // introduce color fringes in resized images.
        let (pixels, _) = src.as_chunks::<4>();
        for (x, &[red, green, blue, alpha]) in pixels.iter().enumerate() {
            let premultiply = |c: u8| ((u16::from(c) * u16::from(alpha) + 127) / 255) as u8;
            let rgba = [
                premultiply(red),
                premultiply(green),
                premultiply(blue),
                alpha,
            ];
            unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr(), dst.add(x * 4), 4) };
        }
    }
    unsafe { upload.Unmap(0, None) };

    let mut dest = D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(texture.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let mut src = D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(upload.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: format,
                    Width: pixels.width,
                    Height: pixels.height,
                    Depth: 1,
                    RowPitch: row_pitch,
                },
            },
        },
    };
    unsafe {
        list.CopyTextureRegion(&dest, 0, 0, 0, &src, None);
        ManuallyDrop::drop(&mut dest.pResource);
        ManuallyDrop::drop(&mut src.pResource);
    }
    transition_resource(
        list,
        &texture,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    );
    Ok((texture, upload))
}
