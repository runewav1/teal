//! Direct3D 12 text pipeline.
//!
//! The design follows Windows Terminal's `AtlasEngine`/`BackendD3D`: glyphs are
//! packed into atlas pages, one instance describes one quad, and a single
//! instanced draw call renders a batch sharing an atlas page. The first
//! version uses a simpler instance layout (floats instead of packed 16-bit
//! fields) and uploads whole atlas pages, which is enough for the initial
//! static text surface.

use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_DEBUG, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_SKIP_OPTIMIZATION, D3DCompile,
};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, ID3DInclude};
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1, D3D12_BLEND_DESC, D3D12_BLEND_INV_SRC_ALPHA, D3D12_BLEND_ONE,
    D3D12_BLEND_OP_ADD, D3D12_BLEND_SRC_ALPHA, D3D12_COLOR_WRITE_ENABLE_ALL,
    D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEPTH_STENCIL_DESC, D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_RANGE, D3D12_DESCRIPTOR_RANGE_TYPE_SRV, D3D12_FILL_MODE_SOLID,
    D3D12_FILTER_MIN_MAG_MIP_POINT, D3D12_GPU_DESCRIPTOR_HANDLE,
    D3D12_GRAPHICS_PIPELINE_STATE_DESC, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD, D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
    D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC, D3D12_LOGIC_OP_NOOP,
    D3D12_PIPELINE_STATE_FLAG_NONE, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_RANGE, D3D12_RASTERIZER_DESC,
    D3D12_RENDER_TARGET_BLEND_DESC, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_CONSTANTS,
    D3D12_ROOT_DESCRIPTOR_TABLE, D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0,
    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
    D3D12_ROOT_SIGNATURE_DESC, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    D3D12_SHADER_BYTECODE, D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_PIXEL,
    D3D12_STATIC_BORDER_COLOR_OPAQUE_BLACK, D3D12_STATIC_SAMPLER_DESC, D3D12_SUBRESOURCE_FOOTPRINT,
    D3D12_TEXTURE_ADDRESS_MODE_CLAMP, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_VERTEX_BUFFER_VIEW,
    D3D12SerializeRootSignature, ID3D12DescriptorHeap, ID3D12Device, ID3D12GraphicsCommandList,
    ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::{PCSTR, s};

use crate::font::{AtlasKind, GlyphCache, PAGE_SIZE};

const MAX_SRV_DESCRIPTORS: u32 = 64;
const INITIAL_INSTANCE_CAPACITY: usize = 4096;
const SRV_DESCRIPTOR_COUNT: u32 = MAX_SRV_DESCRIPTORS;

#[repr(C)]
#[derive(Clone, Copy)]
struct Instance {
    position: [f32; 2],
    size: [f32; 2],
    uv: [f32; 4],
    color: [u8; 4],
}

#[derive(Clone, Copy)]
struct Batch {
    kind: AtlasKind,
    page: u32,
    start: u32,
    count: u32,
}

struct BatchBuilder {
    kind: AtlasKind,
    page: u32,
    instances: Vec<Instance>,
}

struct AtlasPageTexture {
    kind: AtlasKind,
    page: u32,
    texture: ID3D12Resource,
    srv_index: u32,
    state: D3D12_RESOURCE_STATES,
}

/// GPU-side text renderer for one surface.
pub(super) struct TextPipeline {
    device: ID3D12Device,
    root_signature: ID3D12RootSignature,
    pipeline_state: ID3D12PipelineState,
    srv_heap: ID3D12DescriptorHeap,
    srv_cpu_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    srv_gpu_start: D3D12_GPU_DESCRIPTOR_HANDLE,
    srv_descriptor_size: u32,
    next_srv: u32,
    pages: Vec<AtlasPageTexture>,
    pending_uploads: Vec<(AtlasKind, u32)>,
    instance_buffer: ID3D12Resource,
    instance_capacity: usize,
    instances: Vec<Instance>,
    batches: Vec<Batch>,
    position_scale: [f32; 2],
    viewport: [f32; 4],
    scissor: RECT,
}

impl TextPipeline {
    pub(super) fn new(device: &ID3D12Device) -> Result<Self> {
        let vertex_shader = compile_shader(include_str!("../shaders/text_vs.hlsl"), s!("vs_5_1"))?;
        let pixel_shader = compile_shader(include_str!("../shaders/text_ps.hlsl"), s!("ps_5_1"))?;
        let root_signature = create_root_signature(device)?;
        let pipeline_state =
            create_pipeline_state(device, &root_signature, &vertex_shader, &pixel_shader)?;

        let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: SRV_DESCRIPTOR_COUNT,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        let srv_heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&heap_desc) }
            .context("failed to create the text SRV descriptor heap")?;
        let srv_cpu_start = unsafe { srv_heap.GetCPUDescriptorHandleForHeapStart() };
        let srv_gpu_start = unsafe { srv_heap.GetGPUDescriptorHandleForHeapStart() };
        let srv_descriptor_size = unsafe {
            device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        };

        let (instance_buffer, instance_capacity) =
            create_instance_buffer(device, INITIAL_INSTANCE_CAPACITY)?;

        Ok(Self {
            device: device.clone(),
            root_signature,
            pipeline_state,
            srv_heap,
            srv_cpu_start,
            srv_gpu_start,
            srv_descriptor_size,
            next_srv: 0,
            pages: Vec::new(),
            pending_uploads: Vec::new(),
            instance_buffer,
            instance_capacity,
            instances: Vec::new(),
            batches: Vec::new(),
            position_scale: [1.0, 1.0],
            viewport: [0.0, 0.0, 1.0, 1.0],
            scissor: RECT {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
        })
    }

    pub(super) fn set_viewport(&mut self, width: u32, height: u32) {
        let width = width.max(1) as f32;
        let height = height.max(1) as f32;
        self.position_scale = [2.0 / width, -2.0 / height];
        self.viewport = [0.0, 0.0, width, height];
        self.scissor = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
    }

    /// Shape `text` and stage one instance per visible glyph.
    pub(super) fn build(
        &mut self,
        cache: &mut GlyphCache,
        text: &str,
        origin_x: f32,
        baseline_y: f32,
        color: [u8; 4],
        bold: bool,
    ) -> Result<()> {
        self.instances.clear();
        self.batches.clear();

        let mut builders: Vec<BatchBuilder> = Vec::new();
        let mut pen_x = origin_x;

        for run in cache.shape(text) {
            for glyph in &run.glyphs {
                if let Some(region) = cache.glyph(run.face, glyph.glyph_id, bold) {
                    let builder = match builders
                        .iter()
                        .position(|b| b.kind == region.kind && b.page == region.page)
                    {
                        Some(index) => index,
                        None => {
                            builders.push(BatchBuilder {
                                kind: region.kind,
                                page: region.page,
                                instances: Vec::new(),
                            });
                            builders.len() - 1
                        }
                    };
                    builders[builder].instances.push(Instance {
                        position: [
                            pen_x + glyph.x_offset + region.left as f32,
                            baseline_y - glyph.y_offset - region.top as f32,
                        ],
                        size: [region.width as f32, region.height as f32],
                        uv: region.uv(),
                        color,
                    });
                }
                pen_x += glyph.x_advance;
            }
        }

        // New glyphs mark their atlas pages dirty. Upload whole pages for now;
        // the page size is modest and this only happens when the atlas grows.
        for (kind, page, _region) in cache.take_dirty() {
            if !self.pending_uploads.contains(&(kind, page)) {
                self.pending_uploads.push((kind, page));
            }
        }

        builders.sort_by_key(|b| {
            (
                match b.kind {
                    AtlasKind::Alpha => 0u8,
                    AtlasKind::Color => 1u8,
                },
                b.page,
            )
        });
        for builder in builders {
            let start = self.instances.len() as u32;
            let count = builder.instances.len() as u32;
            self.instances.extend_from_slice(&builder.instances);
            self.batches.push(Batch {
                kind: builder.kind,
                page: builder.page,
                start,
                count,
            });
        }

        self.ensure_instance_capacity(self.instances.len())?;
        self.upload_instances()
    }

    /// Record atlas texture creation/uploads for the current frame.
    ///
    /// The returned resources must stay alive until the frame fence has been
    /// signaled.
    pub(super) fn upload_atlases(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        cache: &GlyphCache,
    ) -> Result<Vec<ID3D12Resource>> {
        let mut keepalive = Vec::new();
        let pending = std::mem::take(&mut self.pending_uploads);

        for (kind, page) in pending {
            let page_index = self.ensure_page_texture(kind, page)?;
            let atlas_page = match kind {
                AtlasKind::Alpha => cache
                    .atlas()
                    .alpha()
                    .pages()
                    .get(page as usize)
                    .context("missing alpha atlas page")?,
                AtlasKind::Color => cache
                    .atlas()
                    .color()
                    .pages()
                    .get(page as usize)
                    .context("missing color atlas page")?,
            };

            let bpp = kind.bytes_per_pixel();
            let row_pitch = align_to(PAGE_SIZE as usize * bpp, 256) as u32;
            let upload = create_upload_buffer(&self.device, row_pitch as u64 * PAGE_SIZE as u64)?;

            let mut mapped = std::ptr::null_mut();
            unsafe {
                upload.Map(
                    0,
                    Some(&D3D12_RANGE { Begin: 0, End: 0 }),
                    Some(&mut mapped),
                )
            }
            .context("failed to map the atlas upload buffer")?;
            for row in 0..PAGE_SIZE as usize {
                let source_start = row * PAGE_SIZE as usize * bpp;
                let source =
                    &atlas_page.pixels()[source_start..source_start + PAGE_SIZE as usize * bpp];
                let destination = unsafe { (mapped as *mut u8).add(row * row_pitch as usize) };
                unsafe {
                    std::ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len())
                };
            }
            unsafe { upload.Unmap(0, None) };

            let texture = self.pages[page_index].texture.clone();
            let previous_state = self.pages[page_index].state;
            if previous_state != D3D12_RESOURCE_STATE_COPY_DEST {
                transition_resource(
                    command_list,
                    &texture,
                    previous_state,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
            }

            let mut destination = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(texture.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let mut source = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(upload.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: match kind {
                                AtlasKind::Alpha => DXGI_FORMAT_R8_UNORM,
                                AtlasKind::Color => DXGI_FORMAT_R8G8B8A8_UNORM,
                            },
                            Width: PAGE_SIZE,
                            Height: PAGE_SIZE,
                            Depth: 1,
                            RowPitch: row_pitch,
                        },
                    },
                },
            };
            unsafe {
                command_list.CopyTextureRegion(&destination, 0, 0, 0, &source, None);
                ManuallyDrop::drop(&mut destination.pResource);
                ManuallyDrop::drop(&mut source.pResource);
            }

            transition_resource(
                command_list,
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
            self.pages[page_index].state = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
            keepalive.push(upload);
        }

        Ok(keepalive)
    }

    /// Record the instanced draws for the staged text.
    pub(super) fn draw(&self, command_list: &ID3D12GraphicsCommandList) {
        if self.instances.is_empty() || self.batches.is_empty() {
            return;
        }

        let view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: unsafe { self.instance_buffer.GetGPUVirtualAddress() },
            SizeInBytes: (self.instances.len() * size_of::<Instance>()) as u32,
            StrideInBytes: size_of::<Instance>() as u32,
        };
        let viewport = windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT {
            TopLeftX: self.viewport[0],
            TopLeftY: self.viewport[1],
            Width: self.viewport[2],
            Height: self.viewport[3],
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            command_list.SetGraphicsRootSignature(&self.root_signature);
            command_list.SetPipelineState(&self.pipeline_state);
            command_list.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
            command_list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            command_list.IASetVertexBuffers(0, Some(&[view]));
            command_list.RSSetViewports(&[viewport]);
            command_list.RSSetScissorRects(&[self.scissor]);

            for batch in &self.batches {
                let mode = match batch.kind {
                    AtlasKind::Alpha => 0u32,
                    AtlasKind::Color => 1u32,
                };
                let constants = [
                    self.position_scale[0].to_bits(),
                    self.position_scale[1].to_bits(),
                    mode,
                    0,
                ];
                command_list.SetGraphicsRoot32BitConstants(
                    1,
                    constants.len() as u32,
                    constants.as_ptr() as *const c_void,
                    0,
                );

                let Some(page) = self
                    .pages
                    .iter()
                    .find(|page| page.kind == batch.kind && page.page == batch.page)
                else {
                    continue;
                };
                let gpu_handle = D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: self.srv_gpu_start.ptr
                        + page.srv_index as u64 * self.srv_descriptor_size as u64,
                };
                command_list.SetGraphicsRootDescriptorTable(0, gpu_handle);
                command_list.DrawInstanced(6, batch.count, 0, batch.start);
            }
        }
    }

    fn ensure_instance_capacity(&mut self, needed: usize) -> Result<()> {
        if needed <= self.instance_capacity {
            return Ok(());
        }
        let (buffer, capacity) = create_instance_buffer(&self.device, needed)?;
        self.instance_buffer = buffer;
        self.instance_capacity = capacity;
        Ok(())
    }

    fn upload_instances(&self) -> Result<()> {
        if self.instances.is_empty() {
            return Ok(());
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.instances.as_ptr() as *const u8,
                self.instances.len() * size_of::<Instance>(),
            )
        };
        let mut mapped = std::ptr::null_mut();
        unsafe {
            self.instance_buffer.Map(
                0,
                Some(&D3D12_RANGE { Begin: 0, End: 0 }),
                Some(&mut mapped),
            )
        }
        .context("failed to map the text instance buffer")?;
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped as *mut u8, bytes.len());
            self.instance_buffer.Unmap(0, None);
        }
        Ok(())
    }

    fn ensure_page_texture(&mut self, kind: AtlasKind, page: u32) -> Result<usize> {
        if let Some(index) = self
            .pages
            .iter()
            .position(|entry| entry.kind == kind && entry.page == page)
        {
            return Ok(index);
        }
        if self.next_srv >= MAX_SRV_DESCRIPTORS {
            bail!("text atlas SRV heap exhausted");
        }

        let format = match kind {
            AtlasKind::Alpha => DXGI_FORMAT_R8_UNORM,
            AtlasKind::Color => DXGI_FORMAT_R8G8B8A8_UNORM,
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: PAGE_SIZE as u64,
            Height: PAGE_SIZE,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: windows::Win32::Graphics::Direct3D12::D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: windows::Win32::Graphics::Direct3D12::D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let mut resource = None;
        unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut resource,
            )
        }
        .context("failed to create a glyph atlas texture")?;
        let texture: ID3D12Resource =
            resource.context("atlas texture creation returned no resource")?;

        let srv_index = self.next_srv;
        self.next_srv += 1;
        let cpu_handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.srv_cpu_start.ptr + srv_index as usize * self.srv_descriptor_size as usize,
        };
        unsafe {
            self.device
                .CreateShaderResourceView(&texture, None, cpu_handle)
        };

        self.pages.push(AtlasPageTexture {
            kind,
            page,
            texture,
            srv_index,
            state: D3D12_RESOURCE_STATE_COPY_DEST,
        });
        Ok(self.pages.len() - 1)
    }
}

fn compile_shader(source: &str, target: PCSTR) -> Result<Vec<u8>> {
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let mut flags = D3DCOMPILE_ENABLE_STRICTNESS;
    if cfg!(debug_assertions) {
        flags |= D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION;
    }

    let result = unsafe {
        D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            s!("mina_text.hlsl"),
            None,
            None::<&ID3DInclude>,
            s!("main"),
            target,
            flags,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };

    if let Err(error) = result {
        let message = errors
            .map(|blob| blob_message(&blob))
            .unwrap_or_else(|| error.message());
        bail!("text shader compilation failed: {message}");
    }

    let blob = blob.context("shader compilation returned no bytecode")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

fn blob_message(blob: &ID3DBlob) -> String {
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    String::from_utf8_lossy(bytes).into_owned()
}

fn create_root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let parameters = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 4,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: windows::Win32::Graphics::Direct3D12::D3D12_COMPARISON_FUNC_ALWAYS,
        BorderColor: D3D12_STATIC_BORDER_COLOR_OPAQUE_BLACK,
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    };

    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    unsafe {
        D3D12SerializeRootSignature(
            &desc,
            D3D_ROOT_SIGNATURE_VERSION_1,
            &mut blob,
            Some(&mut errors),
        )
    }
    .map_err(|error| {
        let message = errors
            .as_ref()
            .map(blob_message)
            .unwrap_or_else(|| error.message());
        anyhow::anyhow!("failed to serialize the text root signature: {message}")
    })?;
    let blob = blob.context("root signature serialization returned no blob")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    unsafe { device.CreateRootSignature(0, bytes) }
        .context("failed to create the text root signature")
}

fn create_pipeline_state(
    device: &ID3D12Device,
    root_signature: &ID3D12RootSignature,
    vertex_shader: &[u8],
    pixel_shader: &[u8],
) -> Result<ID3D12PipelineState> {
    let input_layout = [
        input_element(s!("POSITION"), 0, DXGI_FORMAT_R32G32_FLOAT, 0),
        input_element(
            s!("SIZE"),
            0,
            DXGI_FORMAT_R32G32_FLOAT,
            std::mem::offset_of!(Instance, size) as u32,
        ),
        input_element(
            s!("TEXCOORD"),
            0,
            DXGI_FORMAT_R32G32B32A32_FLOAT,
            std::mem::offset_of!(Instance, uv) as u32,
        ),
        input_element(
            s!("COLOR"),
            0,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            std::mem::offset_of!(Instance, color) as u32,
        ),
    ];

    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_SRC_ALPHA,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };

    let rasterizer = D3D12_RASTERIZER_DESC {
        FillMode: D3D12_FILL_MODE_SOLID,
        CullMode: windows::Win32::Graphics::Direct3D12::D3D12_CULL_MODE_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        MultisampleEnable: false.into(),
        AntialiasedLineEnable: false.into(),
        ForcedSampleCount: 0,
        ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF,
    };
    let depth = D3D12_DEPTH_STENCIL_DESC {
        DepthEnable: false.into(),
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
        DepthFunc: windows::Win32::Graphics::Direct3D12::D3D12_COMPARISON_FUNC_ALWAYS,
        StencilEnable: false.into(),
        StencilReadMask: 0,
        StencilWriteMask: 0,
        FrontFace: Default::default(),
        BackFace: Default::default(),
    };
    let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
    rtv_formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;

    let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: ManuallyDrop::new(Some(root_signature.clone())),
        VS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: vertex_shader.as_ptr() as *const c_void,
            BytecodeLength: vertex_shader.len(),
        },
        PS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: pixel_shader.as_ptr() as *const c_void,
            BytecodeLength: pixel_shader.len(),
        },
        BlendState: blend,
        SampleMask: u32::MAX,
        RasterizerState: rasterizer,
        DepthStencilState: depth,
        InputLayout: D3D12_INPUT_LAYOUT_DESC {
            pInputElementDescs: input_layout.as_ptr(),
            NumElements: input_layout.len() as u32,
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        RTVFormats: rtv_formats,
        DSVFormat: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        NodeMask: 0,
        Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
        ..Default::default()
    };
    unsafe { device.CreateGraphicsPipelineState(&desc) }
        .context("failed to create the text pipeline state")
}

fn input_element(
    semantic: PCSTR,
    index: u32,
    format: DXGI_FORMAT,
    offset: u32,
) -> D3D12_INPUT_ELEMENT_DESC {
    D3D12_INPUT_ELEMENT_DESC {
        SemanticName: semantic,
        SemanticIndex: index,
        Format: format,
        InputSlot: 0,
        AlignedByteOffset: offset,
        InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
        InstanceDataStepRate: 1,
    }
}

fn create_instance_buffer(
    device: &ID3D12Device,
    requested: usize,
) -> Result<(ID3D12Resource, usize)> {
    let bytes = requested
        .max(INITIAL_INSTANCE_CAPACITY)
        .saturating_mul(size_of::<Instance>());
    let size = align_to(bytes, 64 * 1024) as u64;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        CPUPageProperty: windows::Win32::Graphics::Direct3D12::D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: windows::Win32::Graphics::Direct3D12::D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut resource,
        )
    }
    .context("failed to create the text instance buffer")?;
    let capacity = (size as usize / size_of::<Instance>()).max(1);
    Ok((
        resource.context("instance buffer creation returned no resource")?,
        capacity,
    ))
}

fn create_upload_buffer(device: &ID3D12Device, size: u64) -> Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        CPUPageProperty: windows::Win32::Graphics::Direct3D12::D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: windows::Win32::Graphics::Direct3D12::D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let mut resource = None;
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut resource,
        )
    }
    .context("failed to create an atlas upload buffer")?;
    resource.context("upload buffer creation returned no resource")
}

fn transition_resource(
    command_list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    let transition = D3D12_RESOURCE_TRANSITION_BARRIER {
        pResource: ManuallyDrop::new(Some(resource.clone())),
        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
        StateBefore: before,
        StateAfter: after,
    };
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(transition),
        },
    };
    unsafe {
        command_list.ResourceBarrier(std::slice::from_ref(&barrier));
        ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
    }
}

fn align_to(value: usize, alignment: usize) -> usize {
    (value + alignment - 1) & !(alignment - 1)
}
