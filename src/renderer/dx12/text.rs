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
use std::ops::Range;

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
    D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_DEPTH_STENCIL_DESC,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_HEAP_DESC,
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
    D3D12_SHADER_BYTECODE, D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0,
    D3D12_SHADER_VISIBILITY_ALL, D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SRV_DIMENSION_TEXTURE2D,
    D3D12_STATIC_BORDER_COLOR_OPAQUE_BLACK, D3D12_STATIC_SAMPLER_DESC, D3D12_SUBRESOURCE_FOOTPRINT,
    D3D12_TEX2D_SRV, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
    D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_VERTEX_BUFFER_VIEW, D3D12SerializeRootSignature,
    ID3D12DescriptorHeap, ID3D12Device, ID3D12GraphicsCommandList, ID3D12PipelineState,
    ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::{PCSTR, s};

use crate::font::{AtlasKind, GlyphCache, PAGE_SIZE};
use crate::renderer::ColorConfig;
use crate::terminal::color::RGB;
use crate::terminal::cursor;
use crate::terminal::page::{Cell as PageCell, Wide};
use crate::terminal::render::{RenderCell, RenderState};
use crate::terminal::style::{Fg, Style};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Background = 0,
    Text = 1,
    Overlay = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchKind {
    Atlas { kind: AtlasKind, page: u32 },
    Solid,
}

#[derive(Clone, Copy)]
struct Batch {
    layer: Layer,
    kind: BatchKind,
    start: u32,
    count: u32,
}

/// The cursor as drawn in the last [`TextPipeline::build`], for effects that
/// track it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DrawnCursor {
    /// `[left, top, right, bottom]` in pixels.
    pub rect: [f32; 4],
    pub color: [u8; 3],
}

/// The batches produced by one pane build.
///
/// Instance data for all panes lives in one buffer; a pane draws only its own
/// contiguous batch range.
#[derive(Debug, Clone)]
pub(super) struct PaneDraw {
    /// Batch range within [`TextPipeline::batches`].
    pub batch_range: Range<usize>,
    /// The pane's cursor, if visible.
    pub cursor: Option<DrawnCursor>,
}

struct BatchBuilder {
    layer: Layer,
    kind: BatchKind,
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
    cursor: Option<DrawnCursor>,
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

        // Slot 0 is a null SRV so the pixel-shader table is always bound,
        // including for solid-only batches.
        let null_srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe {
            device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&null_srv), srv_cpu_start)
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
            next_srv: 1,
            pages: Vec::new(),
            pending_uploads: Vec::new(),
            instance_buffer,
            instance_capacity,
            instances: Vec::new(),
            batches: Vec::new(),
            cursor: None,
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

    /// Clip subsequent draws to a pane rectangle in surface pixels.
    pub(super) fn set_scissor(&mut self, x: u32, y: u32, width: u32, height: u32) {
        self.scissor = RECT {
            left: x as i32,
            top: y as i32,
            right: x.saturating_add(width.max(1)) as i32,
            bottom: y.saturating_add(height.max(1)) as i32,
        };
    }

    /// Convert the terminal render state into background, glyph, decoration,
    /// and cursor instances.
    pub(super) fn build(
        &mut self,
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        origin_x: f32,
        origin_y: f32,
    ) -> Result<()> {
        self.begin_frame();
        self.build_pane(cache, state, colors, origin_x, origin_y)?;
        self.finish_frame()
    }

    /// Start a multi-pane frame by clearing the previous frame's geometry.
    pub(super) fn begin_frame(&mut self) {
        self.instances.clear();
        self.batches.clear();
    }

    /// Append one pane to the current frame.
    ///
    /// The caller must call [`Self::begin_frame`] first, then
    /// [`Self::finish_frame`] after all panes are built. Each pane returns the
    /// batch range that [`Self::draw_background_range`] and
    /// [`Self::draw_foreground_range`] should draw.
    pub(super) fn build_pane(
        &mut self,
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        origin_x: f32,
        origin_y: f32,
    ) -> Result<PaneDraw> {
        let metrics = *cache.metrics();
        let cell_width = metrics.cell_width.max(1) as f32;
        let cell_height = metrics.cell_height.max(1) as f32;
        let baseline_in_cell = (metrics.cell_height - metrics.cell_baseline) as f32;
        let default_bg = rgba(state.colors.background, 255);
        let faint_alpha = unit_alpha(colors.faint_opacity);

        let cursor = CursorState::new(state, colors, cell_width, cell_height, origin_x, origin_y);
        let mut builders: Vec<BatchBuilder> = Vec::new();

        let range = state.row_data_range();
        for (row_index, row) in state.row_data[range.start..range.end].iter().enumerate() {
            let y = state.viewport_y(range.start + row_index);
            if y < 0 || y >= i32::from(state.rows) as isize {
                continue;
            }
            let y = y as u32;
            let row_top = origin_y + y as f32 * cell_height;
            let baseline = row_top + baseline_in_cell;

            for (x, cell) in row.cells.iter().enumerate().take(usize::from(state.cols)) {
                let x = x as u32;
                let wide = cell.raw.wide();
                if matches!(wide, Wide::SpacerTail | Wide::SpacerHead) {
                    continue;
                }
                let width_cells = if matches!(wide, Wide::Wide) { 2 } else { 1 };
                let selected = row
                    .selection
                    .map(|selection| x >= u32::from(selection[0]) && x <= u32::from(selection[1]))
                    .unwrap_or(false);

                let (style_fg, style_bg) = cell_colors(state, colors, cell);
                let inverse = cell.style.inverse();
                let (mut bg, mut fg) = if inverse {
                    (style_fg, style_bg)
                } else {
                    (style_bg, style_fg)
                };
                if selected {
                    bg = colors
                        .selection_background
                        .map_or(state.colors.foreground, |color| {
                            color.resolve(style_fg, style_bg, inverse)
                        });
                    fg = colors
                        .selection_foreground
                        .map_or(state.colors.background, |color| {
                            color.resolve(style_fg, style_bg, inverse)
                        });
                }

                let cursor_block = cursor
                    .as_ref()
                    .is_some_and(|cursor| cursor.is_block() && cursor.covers(x, y));
                if cursor_block {
                    fg = colors.cursor_text.map_or(state.colors.background, |color| {
                        color.resolve(style_fg, style_bg, inverse)
                    });
                }

                let alpha = if cell.style.faint() { faint_alpha } else { 255 };
                let bg = rgba(bg, 255);
                let fg = rgba(fg, alpha);

                if bg != default_bg {
                    push_solid(
                        &mut builders,
                        Layer::Background,
                        [origin_x + x as f32 * cell_width, row_top],
                        [cell_width * width_cells as f32, cell_height],
                        bg,
                    );
                }

                if cell.style.invisible() {
                    continue;
                }

                let cell_origin_x = origin_x + x as f32 * cell_width;
                let cell_width_px = cell_width * width_cells as f32;

                if cell.style.underline() != crate::terminal::sgr::Underline::None {
                    let color = cell
                        .style
                        .resolved_underline_color(&state.colors.palette)
                        .map(|color| rgba(color, alpha))
                        .unwrap_or(fg);
                    push_solid(
                        &mut builders,
                        Layer::Background,
                        [cell_origin_x, row_top + metrics.underline_position as f32],
                        [cell_width_px, metrics.underline_thickness.max(1) as f32],
                        color,
                    );
                }
                if cell.style.overline() {
                    push_solid(
                        &mut builders,
                        Layer::Background,
                        [cell_origin_x, row_top + metrics.overline_position as f32],
                        [cell_width_px, metrics.overline_thickness.max(1) as f32],
                        fg,
                    );
                }

                let text = cell_text(cell);
                if !text.is_empty() && text != "\u{20}" {
                    let mut pen_x = cell_origin_x;
                    for run in cache.shape(&text) {
                        for glyph in &run.glyphs {
                            if let Some(region) =
                                cache.glyph(run.face, glyph.glyph_id, cell.style.bold())
                            {
                                push_atlas(
                                    &mut builders,
                                    Layer::Text,
                                    region.kind,
                                    region.page,
                                    Instance {
                                        // The atlas is point-sampled, so
                                        // quads must sit on whole pixels.
                                        position: [
                                            (pen_x + glyph.x_offset).round() + region.left as f32,
                                            (baseline - glyph.y_offset).round() - region.top as f32,
                                        ],
                                        size: [region.width as f32, region.height as f32],
                                        uv: region.uv(),
                                        color: fg,
                                    },
                                );
                            }
                            pen_x += glyph.x_advance;
                        }
                    }
                }

                if cell.style.strikethrough() {
                    push_solid(
                        &mut builders,
                        Layer::Overlay,
                        [
                            cell_origin_x,
                            row_top + metrics.strikethrough_position as f32,
                        ],
                        [cell_width_px, metrics.strikethrough_thickness.max(1) as f32],
                        fg,
                    );
                }
            }
        }

        self.cursor = cursor.as_ref().map(|cursor| DrawnCursor {
            rect: cursor.rect(),
            color: [cursor.color[0], cursor.color[1], cursor.color[2]],
        });
        if let Some(cursor) = cursor {
            cursor.push(&mut builders);
        }

        // New glyphs mark their atlas pages dirty. Upload whole pages for now;
        // the page size is modest and this only happens when the atlas grows.
        for (kind, page, _region) in cache.take_dirty() {
            if !self.pending_uploads.contains(&(kind, page)) {
                self.pending_uploads.push((kind, page));
            }
        }

        builders.sort_by_key(|builder| {
            (
                builder.layer as u8,
                match builder.kind {
                    BatchKind::Atlas { kind, .. } => match kind {
                        AtlasKind::Alpha => 0u8,
                        AtlasKind::Color => 1u8,
                    },
                    BatchKind::Solid => 2u8,
                },
                match builder.kind {
                    BatchKind::Atlas { page, .. } => page,
                    BatchKind::Solid => 0,
                },
            )
        });

        let batch_start = self.batches.len();
        for builder in builders {
            let start = self.instances.len() as u32;
            let count = builder.instances.len() as u32;
            if count == 0 {
                continue;
            }
            self.instances.extend_from_slice(&builder.instances);
            self.batches.push(Batch {
                layer: builder.layer,
                kind: builder.kind,
                start,
                count,
            });
        }

        Ok(PaneDraw {
            batch_range: batch_start..self.batches.len(),
            cursor: self.cursor,
        })
    }

    /// Upload the completed frame's instance data.
    pub(super) fn finish_frame(&mut self) -> Result<()> {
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

    /// The cursor drawn by the last [`Self::build`], if it was visible.
    pub(super) fn cursor(&self) -> Option<DrawnCursor> {
        self.cursor
    }

    /// Record the cell-background layer: backgrounds, under/overlines, and a
    /// block cursor.
    pub(super) fn draw_background(&self, command_list: &ID3D12GraphicsCommandList) {
        self.draw_background_range(command_list, &(0..self.batches.len()));
    }

    /// Record the cell-background layer for one pane's batch range.
    pub(super) fn draw_background_range(
        &self,
        command_list: &ID3D12GraphicsCommandList,
        range: &Range<usize>,
    ) {
        self.draw_layers(command_list, |layer| layer == Layer::Background, range);
    }

    /// Record glyphs and the overlay layer (strikethrough, non-block cursors).
    pub(super) fn draw_foreground(&self, command_list: &ID3D12GraphicsCommandList) {
        self.draw_foreground_range(command_list, &(0..self.batches.len()));
    }

    /// Record glyphs and overlays for one pane's batch range.
    pub(super) fn draw_foreground_range(
        &self,
        command_list: &ID3D12GraphicsCommandList,
        range: &Range<usize>,
    ) {
        self.draw_layers(command_list, |layer| layer != Layer::Background, range);
    }

    fn draw_layers(
        &self,
        command_list: &ID3D12GraphicsCommandList,
        include: impl Fn(Layer) -> bool,
        range: &Range<usize>,
    ) {
        if self.instances.is_empty()
            || !self.batches[range.clone()]
                .iter()
                .any(|batch| include(batch.layer))
        {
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
            command_list.SetGraphicsRootDescriptorTable(0, self.srv_gpu_start);

            for batch in self.batches[range.clone()]
                .iter()
                .filter(|batch| include(batch.layer))
            {
                let (mode, descriptor) = match batch.kind {
                    BatchKind::Atlas { kind, page } => {
                        let Some(page_entry) = self
                            .pages
                            .iter()
                            .find(|entry| entry.kind == kind && entry.page == page)
                        else {
                            continue;
                        };
                        let mode = match kind {
                            AtlasKind::Alpha => 0u32,
                            AtlasKind::Color => 1u32,
                        };
                        let gpu_handle = D3D12_GPU_DESCRIPTOR_HANDLE {
                            ptr: self.srv_gpu_start.ptr
                                + page_entry.srv_index as u64 * self.srv_descriptor_size as u64,
                        };
                        (mode, Some(gpu_handle))
                    }
                    BatchKind::Solid => (2u32, None),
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

                if let Some(descriptor) = descriptor {
                    command_list.SetGraphicsRootDescriptorTable(0, descriptor);
                }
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

/// A cell's style colors `(fg, bg)` before inversion and selection, with
/// `bold-color` applied.
fn cell_colors(state: &RenderState, colors: &ColorConfig, cell: &RenderCell) -> (RGB, RGB) {
    style_colors(state, colors, cell.style, &cell.raw)
}

fn style_colors(
    state: &RenderState,
    colors: &ColorConfig,
    style: Style,
    raw: &PageCell,
) -> (RGB, RGB) {
    let bg = style
        .bg(raw, &state.colors.palette)
        .unwrap_or(state.colors.background);
    let fg = style.fg(Fg {
        default: state.colors.foreground,
        palette: &state.colors.palette,
        bold: colors.bold,
    });
    (fg, bg)
}

/// Convert a `0.0..=1.0` opacity to an 8-bit alpha.
fn unit_alpha(opacity: f32) -> u8 {
    (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn rgba(color: RGB, alpha: u8) -> [u8; 4] {
    [color.r, color.g, color.b, alpha]
}

fn cell_text(cell: &RenderCell) -> String {
    let mut text = String::new();
    let codepoint = cell.raw.codepoint();
    if codepoint != 0
        && let Some(ch) = char::from_u32(codepoint)
    {
        text.push(ch);
    }
    for codepoint in &cell.grapheme {
        if let Some(ch) = char::from_u32(*codepoint) {
            text.push(ch);
        }
    }
    text
}

fn builder_index(builders: &mut Vec<BatchBuilder>, layer: Layer, kind: BatchKind) -> usize {
    match builders
        .iter()
        .position(|builder| builder.layer == layer && builder.kind == kind)
    {
        Some(index) => index,
        None => {
            builders.push(BatchBuilder {
                layer,
                kind,
                instances: Vec::new(),
            });
            builders.len() - 1
        }
    }
}

fn push_solid(
    builders: &mut Vec<BatchBuilder>,
    layer: Layer,
    position: [f32; 2],
    size: [f32; 2],
    color: [u8; 4],
) {
    let index = builder_index(builders, layer, BatchKind::Solid);
    builders[index].instances.push(Instance {
        position,
        size,
        uv: [0.0; 4],
        color,
    });
}

fn push_atlas(
    builders: &mut Vec<BatchBuilder>,
    layer: Layer,
    kind: AtlasKind,
    page: u32,
    instance: Instance,
) {
    let index = builder_index(builders, layer, BatchKind::Atlas { kind, page });
    builders[index].instances.push(instance);
}

/// Bar cursor width in pixels.
const BAR_WIDTH: f32 = 2.0;
/// Underline cursor thickness in pixels.
const UNDERLINE_THICKNESS: f32 = 2.0;

struct CursorState {
    x: u32,
    y: u32,
    width_cells: u32,
    style: cursor::Style,
    color: [u8; 4],
    origin_x: f32,
    origin_y: f32,
    cell_width: f32,
    cell_height: f32,
}

impl CursorState {
    fn new(
        state: &RenderState,
        colors: &ColorConfig,
        cell_width: f32,
        cell_height: f32,
        origin_x: f32,
        origin_y: f32,
    ) -> Option<Self> {
        if !state.cursor.visible {
            return None;
        }
        let viewport = state.cursor.viewport?;
        let width_cells = if viewport.wide_tail || matches!(state.cursor.cell.wide(), Wide::Wide) {
            2
        } else {
            1
        };
        let x = if viewport.wide_tail {
            viewport.x.saturating_sub(1)
        } else {
            viewport.x
        };
        let color = state.colors.cursor.unwrap_or_else(|| {
            colors
                .cursor_color
                .map_or(state.colors.foreground, |color| {
                    let style = state.cursor.style;
                    let (fg, bg) = style_colors(state, colors, style, &state.cursor.cell);
                    color.resolve(fg, bg, style.inverse())
                })
        });
        Some(Self {
            x: u32::from(x),
            y: u32::from(viewport.y),
            width_cells,
            style: state.cursor.visual_style,
            color: rgba(color, unit_alpha(colors.cursor_opacity)),
            origin_x,
            origin_y,
            cell_width,
            cell_height,
        })
    }

    fn is_block(&self) -> bool {
        self.style == cursor::Style::Block
    }

    fn covers(&self, x: u32, y: u32) -> bool {
        y == self.y && x >= self.x && x < self.x + self.width_cells
    }

    /// The bounding rectangle of what [`Self::push`] draws, as
    /// `[left, top, right, bottom]`. Hollow blocks use the full cell, like
    /// Kitty and Partty's outline cursor.
    fn rect(&self) -> [f32; 4] {
        let x = self.origin_x + self.x as f32 * self.cell_width;
        let y = self.origin_y + self.y as f32 * self.cell_height;
        let width = self.cell_width * self.width_cells as f32;
        let height = self.cell_height;
        match self.style {
            cursor::Style::Block | cursor::Style::BlockHollow => [x, y, x + width, y + height],
            cursor::Style::Bar => [x, y, x + BAR_WIDTH.min(width), y + height],
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                [x, y + height - thickness, x + width, y + height]
            }
        }
    }

    fn push(&self, builders: &mut Vec<BatchBuilder>) {
        let x = self.origin_x + self.x as f32 * self.cell_width;
        let y = self.origin_y + self.y as f32 * self.cell_height;
        let width = self.cell_width * self.width_cells as f32;
        let height = self.cell_height;

        match self.style {
            cursor::Style::Block => {
                push_solid(
                    builders,
                    Layer::Background,
                    [x, y],
                    [width, height],
                    self.color,
                );
            }
            cursor::Style::BlockHollow => {
                let thickness = 1.0;
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x, y],
                    [width, thickness],
                    self.color,
                );
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x, y + height - thickness],
                    [width, thickness],
                    self.color,
                );
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x, y],
                    [thickness, height],
                    self.color,
                );
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x + width - thickness, y],
                    [thickness, height],
                    self.color,
                );
            }
            cursor::Style::Bar => {
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x, y],
                    [BAR_WIDTH.min(width), height],
                    self.color,
                );
            }
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                push_solid(
                    builders,
                    Layer::Overlay,
                    [x, y + height - thickness],
                    [width, thickness],
                    self.color,
                );
            }
        }
    }
}

pub(super) fn compile_shader(source: &str, target: PCSTR) -> Result<Vec<u8>> {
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

pub(super) fn blob_message(blob: &ID3DBlob) -> String {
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
