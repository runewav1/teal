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
use std::time::Instant;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1, D3D12_BLEND_DESC, D3D12_BLEND_INV_SRC_ALPHA, D3D12_BLEND_ONE,
    D3D12_BLEND_OP_ADD, D3D12_BLEND_SRC_ALPHA, D3D12_COLOR_WRITE_ENABLE_ALL,
    D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_DEPTH_STENCIL_DESC,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_RANGE, D3D12_DESCRIPTOR_RANGE_TYPE_SRV, D3D12_FILL_MODE_SOLID,
    D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D12_FILTER_MIN_MAG_MIP_POINT,
    D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_GRAPHICS_PIPELINE_STATE_DESC, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA, D3D12_INPUT_ELEMENT_DESC,
    D3D12_INPUT_LAYOUT_DESC, D3D12_LOGIC_OP_NOOP, D3D12_PIPELINE_STATE_FLAG_NONE,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_RANGE,
    D3D12_RASTERIZER_DESC, D3D12_RENDER_TARGET_BLEND_DESC, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_CONSTANTS, D3D12_ROOT_DESCRIPTOR_TABLE,
    D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, D3D12_ROOT_SIGNATURE_DESC,
    D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, D3D12_SHADER_BYTECODE,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0,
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

use std::sync::Arc;

use crate::font::{AtlasKind, DirtyRegion, GlyphCache, PAGE_SIZE, ShapedRun};
use crate::renderer::text_sizing::{
    BlockPaint, QuadKind, alignment, cell_shaped_runs, draw_row, glyph_x_offset,
};
use crate::renderer::{CellColor, ColorConfig, PaneFrame};
use crate::terminal::color::{CellColorOverride, RGB};
use crate::terminal::cursor;
use crate::terminal::page::{Cell as PageCell, ContentTag, Wide};
use crate::terminal::render::{Dirty, RenderCell, RenderState};
use crate::terminal::style::{Fg, Style};
use crate::terminal::text_sizing::FractionalSize;

use super::shader::blob_message;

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
    Atlas {
        kind: AtlasKind,
        page: u32,
    },
    Solid,
    /// Premultiplied solid fill written with blending disabled.
    ///
    /// Used for block glyphs that must replace the cell background beneath
    /// them so the glyph and background share one surface opacity.
    OpaqueSolid,
}

#[derive(Clone, Copy)]
struct Batch {
    layer: Layer,
    kind: BatchKind,
    start: u32,
    count: u32,
}

/// The cursor geometry in the last [`TextPipeline::build`], even while a blink
/// phase hides it, for effects that track it.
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
    /// Index into [`TextPipeline::frame_bgs`] for the cell-color bitmap.
    bg_index: Option<usize>,
    pub bg_cols: u16,
    pub bg_rows: u16,
    /// Cell size used when the bitmap was built; the bg quad must match it.
    pub cell_size: [f32; 2],
}

pub(super) struct BackgroundPadding {
    pub rect: crate::renderer::SurfaceRect,
    pub extend_top: bool,
    pub extend_bottom: bool,
    pub viewport_rows: u16,
    pub scroll_offset: u32,
}

fn required_bg_extent(draws: &[PaneDraw]) -> (u32, u32) {
    draws
        .iter()
        .filter(|draw| draw.bg_index.is_some())
        .fold((0, 0), |(cols, rows), draw| {
            (
                cols.max(u32::from(draw.bg_cols)),
                rows.max(u32::from(draw.bg_rows)),
            )
        })
}

#[test]
fn background_extent_covers_both_axes_before_the_first_pane_draw() {
    let pane = |cols, rows, bg_index| PaneDraw {
        batch_range: 0..0,
        cursor: None,
        bg_index,
        bg_cols: cols,
        bg_rows: rows,
        cell_size: [8.0, 16.0],
    };
    assert_eq!(required_bg_extent(&[pane(400, 400, None)]), (0, 0));
    assert_eq!(
        required_bg_extent(&[
            pane(80, 24, Some(0)),
            pane(160, 18, Some(1)),
            pane(40, 64, Some(2)),
            pane(400, 400, None),
        ]),
        (160, 64)
    );
}

/// Everything a pane's cached geometry depends on besides content generation.
///
/// Content changes are tracked with [`CachedPane::generation`] and
/// [`RenderState::dirty`] so partial updates can rebuild only dirty rows.
/// Font, padding, DPI, and color changes clear the whole cache.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneKey {
    id: u64,
    focused: bool,
    font_px_bits: u32,
    opacity_bits: u32,
}

impl PaneKey {
    const fn new(pane: &PaneFrame<'_>, font_px: f32, opacity: f32) -> Self {
        Self {
            id: pane.id,
            focused: pane.focused,
            font_px_bits: font_px.to_bits(),
            opacity_bits: opacity.to_bits(),
        }
    }
}

/// One viewport row's instances before they are merged into pane batches.
#[derive(Default)]
struct RowGeometry {
    items: Vec<(Layer, BatchKind, Instance)>,
    has_background: bool,
}

/// One pane's instances and batches, with batch starts relative to the pane.
///
/// Storing batch starts pane-local keeps cached panes independent of the
/// order they are appended in, so a frame can copy an unchanged pane into a
/// new position in the shared instance buffer without rewriting its batches.
struct PaneGeometry {
    rows: Vec<RowGeometry>,
    bg_cells: Arc<Vec<[u8; 4]>>,
    bg_row_count: u16,
    cols: u16,
    row_count: u16,
    cell_size: [f32; 2],
    instances: Vec<Instance>,
    batches: Vec<Batch>,
    cursor: Option<CursorState>,
}

struct CachedPane {
    key: PaneKey,
    generation: u64,
    geometry: PaneGeometry,
}

/// Result of assembling one multi-pane frame.
pub(super) struct FrameBuild {
    /// Panes whose instances were regenerated from the render state.
    pub panes_rebuilt: usize,
    /// Viewport rows that ran the cell walk this frame.
    pub rows_rebuilt: usize,
    /// Time spent in the per-cell walk.
    pub geometry_ns: u64,
    /// Time spent copying cached/new pane instances into the frame.
    pub assemble_ns: u64,
    /// Time spent uploading the assembled instance buffer.
    pub upload_ns: u64,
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
    background_pipeline_state: ID3D12PipelineState,
    srv_heap: ID3D12DescriptorHeap,
    srv_cpu_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    srv_gpu_start: D3D12_GPU_DESCRIPTOR_HANDLE,
    srv_descriptor_size: u32,
    next_srv: u32,
    pages: Vec<AtlasPageTexture>,
    pending_uploads: Vec<(AtlasKind, u32, DirtyRegion)>,
    instance_buffer: ID3D12Resource,
    /// Per-frame instance capacity; the buffer holds `FRAME_COUNT` slots.
    instance_capacity: usize,
    /// Slots already populated with the current assembled instances.
    instance_slots_current: [bool; super::FRAME_COUNT],
    /// Slot currently being recorded.
    frame_index: usize,
    /// Replaced instance buffers kept alive while earlier frames still read
    /// them; dropped once every frame has completed.
    retired_instance_buffers: Vec<ID3D12Resource>,
    instances: Vec<Instance>,
    batches: Vec<Batch>,
    cursor: Option<DrawnCursor>,
    /// Per-pane geometry, retained across frames while the pane is visible.
    panes: Vec<CachedPane>,
    /// Keys of the last assembled frame, in draw order.
    frame_keys: Vec<PaneKey>,
    /// Generations matching [`Self::frame_keys`].
    frame_generations: Vec<u64>,
    /// Draws of the last assembled frame; valid while [`Self::frame_valid`].
    frame_draws: Vec<PaneDraw>,
    /// Cell-color bitmaps for the current frame, indexed by [`PaneDraw::bg_index`].
    frame_bgs: Vec<Arc<Vec<[u8; 4]>>>,
    /// Whether the cached pane geometry matches `frame_keys`.
    frame_valid: bool,
    /// Per-pane geometry reuse; `TEAL_RENDER_CACHE=0` rebuilds every frame.
    cache_enabled: bool,
    /// GPU cell-color bitmap, in pixel-shader resource state between uploads.
    bg_texture: Option<ID3D12Resource>,
    /// SRV slot reserved after the null SRV.
    bg_srv_index: u32,
    bg_capacity: (u32, u32),
    /// Per-frame, per-pane staging buffers for the cell-color bitmap.
    ///
    /// Every pane in a frame records its own copy, but the copies execute
    /// later. Sharing one staging buffer per frame makes each copy read the
    /// last pane's bitmap, so a pane without backgrounds shows another pane's
    /// animation.
    bg_upload: Vec<Vec<Option<ID3D12Resource>>>,
    bg_upload_capacity: Vec<Vec<u64>>,
    /// Per-frame, per-pane one-instance buffers for the cell-color quad.
    bg_quad_upload: Vec<Vec<ID3D12Resource>>,
    position_scale: [f32; 2],
    draw_origin: [f32; 2],
    draw_scale: f32,
    viewport: [f32; 4],
    scissor: RECT,
}

impl TextPipeline {
    pub(super) fn new(device: &ID3D12Device) -> Result<Self> {
        let vertex_shader = shader_bytecode!("text_vs", "vs_5_1")?;
        let pixel_shader = shader_bytecode!("text_ps", "ps_5_1")?;
        let root_signature = create_root_signature(device)?;
        let pipeline_state = create_pipeline_state(
            device,
            &root_signature,
            vertex_shader.as_ref(),
            pixel_shader.as_ref(),
            true,
        )?;
        let background_pipeline_state = create_pipeline_state(
            device,
            &root_signature,
            vertex_shader.as_ref(),
            pixel_shader.as_ref(),
            false,
        )?;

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
        let bg_quad_upload = (0..super::FRAME_COUNT).map(|_| Vec::new()).collect();
        // Slot 0 is the null SRV; slot 1 is reserved for the cell-color bitmap.
        let bg_srv_index = 1u32;

        Ok(Self {
            device: device.clone(),
            root_signature,
            pipeline_state,
            background_pipeline_state,
            srv_heap,
            srv_cpu_start,
            srv_gpu_start,
            srv_descriptor_size,
            next_srv: 2,
            pages: Vec::new(),
            pending_uploads: Vec::new(),
            instance_buffer,
            instance_capacity,
            instance_slots_current: [false; super::FRAME_COUNT],
            frame_index: 0,
            retired_instance_buffers: Vec::new(),
            instances: Vec::new(),
            batches: Vec::new(),
            cursor: None,
            panes: Vec::new(),
            frame_keys: Vec::new(),
            frame_generations: Vec::new(),
            frame_draws: Vec::new(),
            frame_bgs: Vec::new(),
            frame_valid: false,
            cache_enabled: true,
            bg_texture: None,
            bg_srv_index,
            bg_capacity: (0, 0),
            bg_upload: (0..super::FRAME_COUNT).map(|_| Vec::new()).collect(),
            bg_upload_capacity: (0..super::FRAME_COUNT).map(|_| Vec::new()).collect(),
            bg_quad_upload,
            position_scale: [1.0, 1.0],
            draw_origin: [0.0; 2],
            draw_scale: 1.0,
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
    pub(super) fn set_scissor(&mut self, rect: crate::renderer::SurfaceRect) {
        self.scissor = self.scissor_for(rect);
    }

    fn scissor_for(&self, rect: crate::renderer::SurfaceRect) -> RECT {
        let width = self.viewport[2] as u32;
        let height = self.viewport[3] as u32;
        RECT {
            left: rect.x.min(width) as i32,
            top: rect.y.min(height) as i32,
            right: rect.x.saturating_add(rect.width).min(width) as i32,
            bottom: rect.y.saturating_add(rect.height).min(height) as i32,
        }
    }

    pub(super) const fn set_draw_transform(&mut self, origin: [f32; 2], scale: f32) {
        self.draw_origin = origin;
        self.draw_scale = scale;
    }

    /// Convert the terminal render state into background, glyph, decoration,
    /// and cursor instances.
    pub(super) fn build(
        &mut self,
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        surface_opacity: f32,
        background_opacity_cells: bool,
    ) -> Result<()> {
        self.begin_frame();
        self.frame_draws.clear();
        self.frame_bgs.clear();
        let (geometry, _) = Self::build_pane_geometry(
            cache,
            state,
            colors,
            true,
            &mut self.pending_uploads,
            surface_opacity,
            background_opacity_cells,
        )?;
        self.cursor = geometry.cursor.map(CursorState::drawn);
        let draw = self.append_geometry(geometry);
        self.frame_draws.push(draw);
        self.finish_frame().map(|_| ())
    }

    /// Start a multi-pane frame by clearing the previous frame's geometry.
    ///
    /// Per-pane cache entries are kept; only the assembled frame is dropped.
    fn begin_frame(&mut self) {
        self.instances.clear();
        self.batches.clear();
        self.instance_slots_current.fill(false);
        self.frame_valid = false;
    }

    /// Drop every cached pane.
    ///
    /// Call after font, DPI, padding, or color changes, which alter every
    /// pane's instances and invalidate their atlas references.
    pub(super) fn invalidate_geometry(&mut self) {
        self.panes.clear();
        self.frame_keys.clear();
        self.frame_generations.clear();
        self.frame_draws.clear();
        self.frame_bgs.clear();
        self.frame_valid = false;
    }

    pub(super) fn invalidate_atlas_geometry(&mut self) {
        self.pending_uploads.clear();
        self.pages.clear();
        self.next_srv = 2;
        self.bg_texture = None;
        self.bg_capacity = (0, 0);
        self.invalidate_geometry();
    }

    /// Enable or disable per-pane geometry caching.
    ///
    /// Disabling is a development aid (`TEAL_RENDER_CACHE=0`) for comparing
    /// renderer cost against an uncached frame.
    pub(super) fn set_cache_enabled(&mut self, enabled: bool) {
        self.cache_enabled = enabled;
        if !enabled {
            self.invalidate_geometry();
        }
    }

    /// Assemble the instances and batches for one multi-pane frame.
    ///
    /// Geometry is cached per pane and keyed by identity and focus. Content
    /// updates use [`RenderState::dirty`]: unchanged generations reuse the
    /// cache, partial dirt rebuilds only dirty rows, and full dirt rebuilds
    /// the pane. Draw origins and clips do not affect the cache.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_frame(
        &mut self,
        cache: &mut GlyphCache,
        panes: &[PaneFrame<'_>],
        colors: &ColorConfig,
        base_font_size: f32,
        dpi: f32,
        surface_opacity: f32,
        background_opacity_cells: bool,
    ) -> Result<FrameBuild> {
        let key = |pane: &PaneFrame<'_>| {
            PaneKey::new(
                pane,
                crate::renderer::raster_font_px(pane.font_size.unwrap_or(base_font_size), dpi),
                pane.background_opacity(surface_opacity),
            )
        };
        if self.cache_enabled
            && self.frame_valid
            && panes.iter().map(key).eq(self.frame_keys.iter().copied())
            && panes
                .iter()
                .map(|pane| pane.generation)
                .eq(self.frame_generations.iter().copied())
        {
            return Ok(FrameBuild {
                panes_rebuilt: 0,
                rows_rebuilt: 0,
                geometry_ns: 0,
                assemble_ns: 0,
                upload_ns: 0,
            });
        }

        self.begin_frame();
        self.frame_keys.clear();
        self.frame_generations.clear();
        self.frame_draws.clear();
        self.frame_bgs.clear();
        let mut panes_rebuilt = 0;
        let mut rows_rebuilt = 0;
        let mut geometry_ns = 0u64;
        let mut assemble_ns = 0u64;

        for pane in panes {
            let key = key(pane);
            let pane_opacity = pane.background_opacity(surface_opacity);
            self.frame_keys.push(key);
            self.frame_generations.push(pane.generation);
            let cached = if self.cache_enabled {
                self.panes.iter().position(|entry| entry.key.id == key.id)
            } else {
                None
            };

            if self.cache_enabled
                && let Some(index) = cached
                && self.panes[index].key == key
            {
                let cached_pane = &self.panes[index];
                let same_generation = cached_pane.generation == pane.generation;
                let dirty = pane.state.dirty;
                // Cursor movement and visibility changes can leave every
                // cell clean, but still change the cached cursor and glyphs.
                if same_generation
                    || (dirty == Dirty::False
                        && cached_pane.geometry.cursor
                            == CursorState::new(
                                pane.state,
                                colors,
                                cached_pane.geometry.cell_size,
                                pane.focused,
                            ))
                {
                    self.panes[index].generation = pane.generation;
                    let assemble_start = Instant::now();
                    let draw = self.append_cached(index);
                    assemble_ns += assemble_start.elapsed().as_nanos() as u64;
                    self.frame_draws.push(draw);
                    continue;
                }
                if dirty != Dirty::Full {
                    cache.select_size(f32::from_bits(key.font_px_bits))?;
                    let mut geometry =
                        std::mem::replace(&mut self.panes[index].geometry, PaneGeometry::empty());
                    let geometry_start = Instant::now();
                    let rebuilt = Self::patch_pane_geometry(
                        cache,
                        pane.state,
                        colors,
                        pane.focused,
                        &mut geometry,
                        &mut self.pending_uploads,
                        pane_opacity,
                        background_opacity_cells,
                    )?;
                    geometry_ns += geometry_start.elapsed().as_nanos() as u64;
                    self.panes[index].geometry = geometry;
                    rows_rebuilt += rebuilt;
                    panes_rebuilt += 1;
                    self.panes[index].generation = pane.generation;
                    let assemble_start = Instant::now();
                    let draw = self.append_cached(index);
                    assemble_ns += assemble_start.elapsed().as_nanos() as u64;
                    self.frame_draws.push(draw);
                    continue;
                }
            }

            cache.select_size(f32::from_bits(key.font_px_bits))?;
            let geometry_start = Instant::now();
            let (geometry, rebuilt) = Self::build_pane_geometry(
                cache,
                pane.state,
                colors,
                pane.focused,
                &mut self.pending_uploads,
                pane_opacity,
                background_opacity_cells,
            )?;
            geometry_ns += geometry_start.elapsed().as_nanos() as u64;
            rows_rebuilt += rebuilt;
            panes_rebuilt += 1;

            let assemble_start = Instant::now();
            let draw = if self.cache_enabled {
                let index = match cached {
                    Some(index) => {
                        self.panes[index] = CachedPane {
                            key,
                            generation: pane.generation,
                            geometry,
                        };
                        index
                    }
                    None => {
                        self.panes.push(CachedPane {
                            key,
                            generation: pane.generation,
                            geometry,
                        });
                        self.panes.len() - 1
                    }
                };
                self.append_cached(index)
            } else {
                self.append_geometry(geometry)
            };
            assemble_ns += assemble_start.elapsed().as_nanos() as u64;
            self.frame_draws.push(draw);
        }

        // Drop panes that are no longer visible so the cache stays bounded.
        self.panes
            .retain(|entry| self.frame_keys.iter().any(|key| key.id == entry.key.id));

        self.frame_valid = true;

        Ok(FrameBuild {
            panes_rebuilt,
            rows_rebuilt,
            geometry_ns,
            assemble_ns,
            upload_ns: 0,
        })
    }

    pub(super) fn pane_draw(&self, index: usize) -> &PaneDraw {
        &self.frame_draws[index]
    }

    pub(super) const fn pane_draw_count(&self) -> usize {
        self.frame_draws.len()
    }

    pub(super) const fn scissor(&self) -> RECT {
        self.scissor
    }

    /// Build one pane's instances and batches, independent of frame position.
    #[allow(clippy::too_many_arguments)]
    fn build_pane_geometry(
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        focused: bool,
        pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
        surface_opacity: f32,
        background_opacity_cells: bool,
    ) -> Result<(PaneGeometry, usize)> {
        let cols = state.cols;
        let row_count = state.rows.saturating_add(state.overscan.below);
        let metrics = *cache.metrics();
        let mut geometry = PaneGeometry {
            rows: (0..row_count).map(|_| RowGeometry::default()).collect(),
            bg_cells: Arc::default(),
            bg_row_count: 0,
            cols,
            row_count,
            cell_size: [
                metrics.cell_width.max(1) as f32,
                metrics.cell_height.max(1) as f32,
            ],
            instances: Vec::new(),
            batches: Vec::new(),
            cursor: None,
        };
        let rebuilt = Self::fill_pane_geometry(
            cache,
            state,
            colors,
            focused,
            &mut geometry,
            pending_uploads,
            true,
            surface_opacity,
            background_opacity_cells,
        )?;
        Ok((geometry, rebuilt))
    }

    /// Rebuild only dirty rows inside an existing pane geometry.
    #[allow(clippy::too_many_arguments)]
    fn patch_pane_geometry(
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        focused: bool,
        geometry: &mut PaneGeometry,
        pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
        surface_opacity: f32,
        background_opacity_cells: bool,
    ) -> Result<usize> {
        let cols = state.cols;
        let row_count = state.rows.saturating_add(state.overscan.below);
        if geometry.cols != cols || geometry.row_count != row_count {
            *geometry = Self::build_pane_geometry(
                cache,
                state,
                colors,
                focused,
                pending_uploads,
                surface_opacity,
                background_opacity_cells,
            )?
            .0;
            return Ok(usize::from(row_count));
        }
        Self::fill_pane_geometry(
            cache,
            state,
            colors,
            focused,
            geometry,
            pending_uploads,
            false,
            surface_opacity,
            background_opacity_cells,
        )
    }

    /// Walk viewport rows into `geometry`. When `all_rows` is false, only dirty
    /// rows are rebuilt.
    #[allow(clippy::too_many_arguments)]
    fn fill_pane_geometry(
        cache: &mut GlyphCache,
        state: &RenderState,
        colors: &ColorConfig,
        focused: bool,
        geometry: &mut PaneGeometry,
        pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
        all_rows: bool,
        surface_opacity: f32,
        background_opacity_cells: bool,
    ) -> Result<usize> {
        let metrics = *cache.metrics();
        let cell_width = metrics.cell_width.max(1) as f32;
        let cell_height = metrics.cell_height.max(1) as f32;
        geometry.cell_size = [cell_width, cell_height];
        let baseline_in_cell = (metrics.cell_height - metrics.cell_baseline) as f32;
        let faint_alpha = unit_alpha(colors.faint_opacity);
        let cols = usize::from(state.cols);
        let selection_background = cell_color(
            state.colors.selection_background,
            colors.selection_background,
            CellColor::CellForeground,
        );
        let selection_foreground = cell_color(
            state.colors.selection_foreground,
            colors.selection_foreground,
            CellColor::CellBackground,
        );

        let cursor = CursorState::new(state, colors, [cell_width, cell_height], focused);
        // A block cursor changes glyph colors. Refresh its old and new rows
        // when it moves or changes appearance, even if their cells are clean.
        let changed_cursors = if geometry.cursor != cursor {
            [geometry.cursor, cursor].map(|cursor| cursor.filter(CursorState::is_block))
        } else {
            [None; 2]
        };

        let mut rows_rebuilt = 0;
        let bg_cells = Arc::make_mut(&mut geometry.bg_cells);
        let mut ligature_run = cache.terminal_ligatures().then(CellGlyphRun::default);
        let mut block_paint = Vec::new();
        for (y, row) in state
            .row_data
            .iter()
            .skip(state.viewport_start())
            .take(usize::from(geometry.row_count))
            .enumerate()
        {
            let y = y as u32;
            if !all_rows
                && !row.dirty
                && !changed_cursors
                    .iter()
                    .flatten()
                    .any(|cursor| cursor.covers_row(y))
            {
                continue;
            }
            rows_rebuilt += 1;
            let row_top = y as f32 * cell_height;
            let baseline = row_top + baseline_in_cell;
            // One glyph instance per cell is the common case; reserve that
            // plus a few decoration slots so a row does not grow its vector
            // several times per repaint.
            let mut items = Vec::with_capacity(cols.saturating_add(8));
            let row_start = y as usize * cols;
            let had_background = geometry.rows[y as usize].has_background;
            if had_background {
                bg_cells[row_start..][..cols].fill([0; 4]);
            }
            let mut has_background = false;
            let cursor_block_row = cursor
                .as_ref()
                .is_some_and(|cursor| cursor.is_block() && cursor.covers_row(y));
            let plain_row = row.selection.is_none() && !cursor_block_row;
            let plain_fg = rgba(state.colors.foreground, 255);
            if !row.text_blocks.is_empty() {
                block_paint.resize(cols, BlockPaint::default());
            }

            for (x, cell) in row.cells().enumerate().take(cols) {
                let x_u = x as u32;
                let wide = cell.raw.wide();
                // Only a tail shares the wide base's fill. A head occupies
                // the last column of the previous row and owns that cell's fill.
                if wide == Wide::SpacerTail {
                    continue;
                }
                let is_text_block = cell.raw.is_text_block();
                let fractional_size = if is_text_block {
                    None
                } else {
                    cell.raw.fractional_size()
                };

                let link = !state.link_highlight.is_empty()
                    && state
                        .link_highlight
                        .contains(&crate::terminal::point::Coordinate { x: x as u16, y });
                let codepoint = cell.raw.codepoint();
                let cell_shape = cell.grapheme.is_empty()
                    && crate::renderer::cell_glyph::builtin(cache, codepoint);
                let plain = plain_row
                    && !link
                    && !is_text_block
                    && fractional_size.is_none()
                    && cell.style == Style::DEFAULT
                    && !matches!(
                        cell.raw.content_tag(),
                        ContentTag::BgColorPalette | ContentTag::BgColorRgb
                    )
                    && wide != Wide::SpacerHead
                    && !cell_shape;
                if plain {
                    push_terminal_glyphs(
                        cache,
                        ligature_run.as_mut(),
                        &cell,
                        x,
                        [cell_width, baseline],
                        CellGlyphPaint {
                            fg: plain_fg,
                            selected: false,
                            cursor_block: false,
                        },
                        &mut items,
                    );
                    continue;
                }
                let width_cells = if matches!(wide, Wide::Wide) { 2 } else { 1 };
                let selected = row
                    .selection
                    .map(|selection| {
                        x_u >= u32::from(selection[0]) && x_u <= u32::from(selection[1])
                    })
                    .unwrap_or(false)
                    || (is_text_block && row.text_block_selected(x as u16));

                // Plain cells dominate real screens. Their default fg/bg skip
                // two style color resolutions per cell, which shows up on
                // full repaints.
                let (style_fg, explicit_bg) = if cell.style == Style::DEFAULT
                    && !matches!(
                        cell.raw.content_tag(),
                        ContentTag::BgColorPalette | ContentTag::BgColorRgb
                    ) {
                    (state.colors.foreground, None)
                } else {
                    style_colors(state, colors, cell.style, &cell.raw)
                };
                let style_bg = explicit_bg.unwrap_or(state.colors.background);
                let inverse = cell.style.inverse();
                let (mut bg, mut fg) = if inverse {
                    (style_fg, style_bg)
                } else {
                    (style_bg, style_fg)
                };
                if selected {
                    bg = selection_background.map_or(state.colors.foreground, |color| {
                        color.resolve(style_fg, style_bg, inverse)
                    });
                    fg = selection_foreground.map_or(state.colors.background, |color| {
                        color.resolve(style_fg, style_bg, inverse)
                    });
                }

                let block = cursor
                    .as_ref()
                    .filter(|cursor| cursor.is_block() && cursor.covers(x_u, y));
                let cursor_block = block.is_some();
                if let Some(block) = block {
                    fg = block.text_color.map_or(state.colors.background, |color| {
                        color.resolve(style_fg, style_bg, inverse)
                    });
                }

                let alpha = if cell.style.faint() { faint_alpha } else { 255 };
                let fg = rgba(fg, alpha);
                let cell_bg = cell_background(bg, explicit_bg.is_some(), selected || inverse);
                if cell_bg != [0; 4] {
                    if bg_cells.is_empty() {
                        bg_cells.resize(cols * usize::from(geometry.row_count), [0; 4]);
                    }
                    has_background = true;
                    bg_cells[row_start + x] = cell_bg;
                    if width_cells == 2 && x + 1 < cols {
                        bg_cells[row_start + x + 1] = cell_bg;
                    }
                }

                // Block elements used as fills share their cell background's
                // opacity so half-block art blends as one layer.
                let block_opacity = if selected || inverse || cursor_block {
                    1.0
                } else if explicit_bg.is_some() {
                    if background_opacity_cells {
                        surface_opacity.clamp(0.0, 1.0)
                    } else {
                        1.0
                    }
                } else {
                    surface_opacity.clamp(0.0, 1.0)
                };
                let block_alpha = (block_opacity * 255.0).round() as u16;

                let hidden = state.blink_hidden && cell.style.blink();
                if is_text_block {
                    if !row.text_blocks.is_empty() {
                        let mut style = cell.style;
                        if hidden {
                            style.set_invisible(true);
                        }
                        block_paint[x] = BlockPaint {
                            style,
                            color: fg,
                            underline_color: cell
                                .style
                                .resolved_underline_color(&state.colors.palette)
                                .map_or(fg, |color| rgba(color, alpha)),
                            link,
                        };
                    }
                    if let Some(run) = ligature_run.as_mut() {
                        run.flush(cache, [cell_width, baseline], &mut items);
                    }
                    continue;
                }
                if wide == Wide::SpacerHead || cell.style.invisible() || hidden {
                    continue;
                }

                let cell_origin_x = x_u as f32 * cell_width;
                let cell_width_px = cell_width * width_cells as f32;

                if link || cell.style.underline() != crate::terminal::sgr::Underline::None {
                    let color = cell
                        .style
                        .resolved_underline_color(&state.colors.palette)
                        .map(|color| rgba(color, alpha))
                        .unwrap_or(fg);
                    crate::renderer::underline::draw(
                        cell.style.underline(),
                        &metrics,
                        [cell_origin_x, row_top],
                        cell_width_px,
                        1.,
                        |pos, size| {
                            items.push((
                                Layer::Background,
                                BatchKind::Solid,
                                solid_instance(pos, size, color),
                            ));
                        },
                    );
                }
                if cell.style.overline() {
                    items.push((
                        Layer::Background,
                        BatchKind::Solid,
                        solid_instance(
                            [cell_origin_x, row_top + metrics.overline_position as f32],
                            [cell_width_px, metrics.overline_thickness.max(1) as f32],
                            fg,
                        ),
                    ));
                }

                if fractional_size.is_some()
                    && let Some(run) = ligature_run.as_mut()
                {
                    run.flush(cache, [cell_width, baseline], &mut items);
                }
                let glyph_start = items.len();
                let builtin = cell_shape
                    && crate::renderer::cell_glyph::rectangles(
                        codepoint,
                        [cell_width_px as u32, metrics.cell_height],
                        metrics.box_thickness,
                        |[left, top, right, bottom], coverage| {
                            let position = [cell_origin_x + left as f32, row_top + top as f32];
                            let size = [(right - left) as f32, (bottom - top) as f32];
                            // Box-drawing strokes are foreground, just like text.
                            if codepoint >= 0x2580
                                && coverage == 255
                                && alpha == 255
                                && block_alpha < 255
                            {
                                // Premultiply so the background pipeline can
                                // replace the cell fill at the surface opacity.
                                let color = [
                                    (u16::from(fg[0]) * block_alpha / 255) as u8,
                                    (u16::from(fg[1]) * block_alpha / 255) as u8,
                                    (u16::from(fg[2]) * block_alpha / 255) as u8,
                                    block_alpha as u8,
                                ];
                                items.push((
                                    Layer::Text,
                                    BatchKind::OpaqueSolid,
                                    solid_instance(position, size, color),
                                ));
                            } else {
                                let mut color = fg;
                                color[3] =
                                    ((u16::from(alpha) * u16::from(coverage) + 127) / 255) as u8;
                                items.push((
                                    Layer::Text,
                                    BatchKind::Solid,
                                    solid_instance(position, size, color),
                                ));
                            }
                        },
                    );
                if !builtin {
                    let cell_size = [cell_width_px as u32, metrics.cell_height];
                    if cell_shape
                        && let Some(region) = crate::renderer::cell_glyph::mask(
                            cache,
                            codepoint,
                            cell_size,
                            metrics.box_thickness,
                        )
                    {
                        items.push((
                            Layer::Text,
                            BatchKind::Atlas {
                                kind: region.kind,
                                page: region.page,
                            },
                            Instance {
                                position: [cell_origin_x, row_top],
                                size: [cell_width_px, cell_height],
                                uv: region.uv(),
                                color: fg,
                            },
                        ));
                    } else {
                        push_terminal_glyphs(
                            cache,
                            if fractional_size.is_none() {
                                ligature_run.as_mut()
                            } else {
                                None
                            },
                            &cell,
                            x,
                            [cell_width, baseline],
                            CellGlyphPaint {
                                fg,
                                selected,
                                cursor_block,
                            },
                            &mut items,
                        );
                    }
                }
                if let Some(fraction) = fractional_size {
                    scale_cell_glyphs(
                        &mut items[glyph_start..],
                        [cell_origin_x, row_top],
                        [cell_width_px, cell_height],
                        fraction,
                    );
                }

                if cell.style.strikethrough() {
                    items.push((
                        Layer::Overlay,
                        BatchKind::Solid,
                        solid_instance(
                            [
                                cell_origin_x,
                                row_top + metrics.strikethrough_position as f32,
                            ],
                            [cell_width_px, metrics.strikethrough_thickness.max(1) as f32],
                            fg,
                        ),
                    ));
                }
            }
            if let Some(run) = &mut ligature_run {
                run.flush(cache, [cell_width, baseline], &mut items);
            }
            if !row.text_blocks.is_empty() {
                draw_row(
                    cache,
                    &row.text_blocks,
                    &block_paint,
                    [cell_width, cell_height],
                    row_top,
                    |quad| {
                        let (layer, kind) = match quad.kind {
                            QuadKind::Glyph(kind, page) => {
                                (Layer::Text, BatchKind::Atlas { kind, page })
                            }
                            QuadKind::Cell => (Layer::Text, BatchKind::Solid),
                            QuadKind::Decoration => (Layer::Background, BatchKind::Solid),
                            QuadKind::Strike => (Layer::Overlay, BatchKind::Solid),
                        };
                        items.push((
                            layer,
                            kind,
                            Instance {
                                position: quad.position,
                                size: quad.size,
                                uv: quad.uv,
                                color: quad.color,
                            },
                        ));
                    },
                );
            }

            geometry.bg_row_count =
                geometry.bg_row_count - u16::from(had_background) + u16::from(has_background);
            geometry.rows[y as usize] = RowGeometry {
                items,
                has_background,
            };
        }

        // Default cells keep the pane clear. Release the bitmap once the
        // last explicit fill or highlight is gone.
        if geometry.bg_row_count == 0 && !bg_cells.is_empty() {
            *bg_cells = Vec::new();
        }

        let mut cursor_items = Vec::new();
        if let Some(cursor) = cursor {
            cursor.push_items(&mut cursor_items);
        }
        geometry.cursor = cursor;
        assemble_pane_geometry(geometry, &cursor_items);

        collect_atlas_damage(pending_uploads, cache);

        Ok(rows_rebuilt)
    }

    /// Append a cached pane's geometry to the current frame.
    fn append_cached(&mut self, index: usize) -> PaneDraw {
        let entry = &self.panes[index];
        let bg_index = (!entry.geometry.bg_cells.is_empty()).then(|| {
            let index = self.frame_bgs.len();
            self.frame_bgs.push(entry.geometry.bg_cells.clone());
            index
        });
        let bg_cols = entry.geometry.cols;
        let bg_rows = entry.geometry.row_count;
        let cell_size = entry.geometry.cell_size;
        let cursor = entry.geometry.cursor.map(CursorState::drawn);
        let base = self.instances.len() as u32;
        let batch_start = self.batches.len();
        self.instances
            .extend_from_slice(&self.panes[index].geometry.instances);
        for batch in &self.panes[index].geometry.batches {
            self.batches.push(Batch {
                start: batch.start + base,
                ..*batch
            });
        }
        PaneDraw {
            batch_range: batch_start..self.batches.len(),
            cursor,
            bg_index,
            bg_cols,
            bg_rows,
            cell_size,
        }
    }

    /// Append a freshly built pane to the current frame.
    fn append_geometry(&mut self, geometry: PaneGeometry) -> PaneDraw {
        let bg_index = (!geometry.bg_cells.is_empty()).then(|| {
            let index = self.frame_bgs.len();
            self.frame_bgs.push(geometry.bg_cells);
            index
        });
        let base = self.instances.len() as u32;
        let batch_start = self.batches.len();
        self.instances.extend_from_slice(&geometry.instances);
        for batch in &geometry.batches {
            self.batches.push(Batch {
                start: batch.start + base,
                ..*batch
            });
        }
        PaneDraw {
            batch_range: batch_start..self.batches.len(),
            cursor: geometry.cursor.map(CursorState::drawn),
            bg_index,
            bg_cols: geometry.cols,
            bg_rows: geometry.row_count,
            cell_size: geometry.cell_size,
        }
    }

    /// Select the instance and background slot for the frame being recorded.
    pub(super) fn set_frame(&mut self, frame: usize) {
        self.frame_index = frame % super::FRAME_COUNT;
    }

    /// Whether a replaced instance buffer is waiting for all frames to finish.
    pub(super) const fn has_retired(&self) -> bool {
        !self.retired_instance_buffers.is_empty()
    }

    /// Drop instance buffers that no in-flight frame references.
    pub(super) fn clear_retired(&mut self) {
        self.retired_instance_buffers.clear();
    }

    /// Whether the cell-color texture or its SRV must be replaced.
    pub(super) fn bg_growth_needed(&self) -> bool {
        let (cols, rows) = required_bg_extent(&self.frame_draws);
        cols != 0
            && rows != 0
            && (self.bg_texture.is_none() || cols > self.bg_capacity.0 || rows > self.bg_capacity.1)
    }

    /// Number of instances in the assembled frame, for debug metrics.
    pub(super) const fn instance_count(&self) -> usize {
        self.instances.len()
    }

    /// Size of the assembled instance data, for debug metrics.
    pub(super) const fn instance_bytes(&self) -> usize {
        self.instances.len() * size_of::<Instance>()
    }

    /// Populate this back buffer's instance slot if the geometry changed.
    pub(super) fn finish_frame(&mut self) -> Result<bool> {
        self.ensure_instance_capacity(self.instances.len())?;
        if self.instances.is_empty() || self.instance_slots_current[self.frame_index] {
            return Ok(false);
        }
        self.upload_instances()?;
        self.instance_slots_current[self.frame_index] = true;
        Ok(true)
    }

    /// Record atlas texture creation/uploads for the current frame.
    ///
    /// Keep each recorded upload in the frame slot immediately. The command
    /// list still references it at `Close` if recording later fails, and on
    /// submission it remains in use until the frame fence completes.
    pub(super) fn upload_atlases(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        cache: &GlyphCache,
        frame_uploads: &mut Vec<ID3D12Resource>,
    ) -> Result<()> {
        for i in 0..self.pending_uploads.len() {
            let (kind, page, dirty) = self.pending_uploads[i];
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

            let previous_state = self.pages[page_index].state;
            // Initialize the whole texture on first use, including glyph gutters.
            let region = if previous_state == D3D12_RESOURCE_STATE_COPY_DEST {
                DirtyRegion {
                    x: 0,
                    y: 0,
                    width: PAGE_SIZE,
                    height: PAGE_SIZE,
                }
            } else {
                dirty
            };
            let bpp = kind.bytes_per_pixel();
            let row_bytes = region.width as usize * bpp;
            let row_pitch = align_to(row_bytes, 256) as u32;
            let upload = create_upload_buffer(
                &self.device,
                u64::from(row_pitch) * u64::from(region.height),
            )?;

            let mut mapped = std::ptr::null_mut();
            unsafe {
                upload.Map(
                    0,
                    Some(&D3D12_RANGE { Begin: 0, End: 0 }),
                    Some(&mut mapped),
                )
            }
            .context("failed to map the atlas upload buffer")?;
            for row in 0..region.height as usize {
                let source_start =
                    ((row + region.y as usize) * PAGE_SIZE as usize + region.x as usize) * bpp;
                let source = &atlas_page.pixels()[source_start..][..row_bytes];
                let destination = unsafe { (mapped as *mut u8).add(row * row_pitch as usize) };
                unsafe {
                    std::ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len())
                };
            }
            unsafe { upload.Unmap(0, None) };

            let texture = self.pages[page_index].texture.clone();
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
                            Width: region.width,
                            Height: region.height,
                            Depth: 1,
                            RowPitch: row_pitch,
                        },
                    },
                },
            };
            unsafe {
                command_list.CopyTextureRegion(&destination, region.x, region.y, 0, &source, None);
                ManuallyDrop::drop(&mut destination.pResource);
                ManuallyDrop::drop(&mut source.pResource);
            }

            transition_resource(
                command_list,
                &texture,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            );
            frame_uploads.push(upload);
        }

        Ok(())
    }

    pub(super) fn atlas_uploads_submitted(&mut self) {
        // Recording can fail later in the frame. Consume damage only once
        // the copies and their resource transitions are on the queue.
        for (kind, page, _) in self.pending_uploads.drain(..) {
            let texture = self
                .pages
                .iter_mut()
                .find(|entry| entry.kind == kind && entry.page == page)
                .expect("a submitted atlas upload has a texture");
            texture.state = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        }
    }
    /// The cursor drawn by the last [`Self::build`], if it was visible.
    pub(super) const fn cursor(&self) -> Option<DrawnCursor> {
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

    /// Blend a solid color over the current scissor without adding an instance.
    pub(super) fn draw_pane_overlay(
        &self,
        command_list: &ID3D12GraphicsCommandList,
        color: [u8; 4],
    ) {
        self.bind_draw_state(command_list);
        self.set_draw_constants(command_list, 3, u32::from_le_bytes(color));
        // The shader ignores the instance in overlay mode.
        unsafe { command_list.DrawInstanced(6, 1, 0, 0) };
    }

    /// Size the shared background texture before any pane records a draw.
    /// Neither the texture nor its SRV may be replaced mid-command list.
    pub(super) fn prepare_cell_backgrounds(&mut self) -> Result<()> {
        let (cols, rows) = required_bg_extent(&self.frame_draws);
        if cols != 0 && rows != 0 {
            self.ensure_bg_texture(cols, rows)?;
        }
        Ok(())
    }

    /// Upload one pane's cell-color bitmap and draw it as a grid-sized quad.
    ///
    /// The quad is `cols×cell_width` by `rows×cell_height` in pane-local
    /// pixels so each texel lines up with the glyph grid. Stretching to the
    /// content scissor left leftover pixels and shifted highlights.
    ///
    pub(super) fn draw_cell_backgrounds(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        draw: &PaneDraw,
        opacity: f32,
        padding: Option<BackgroundPadding>,
    ) -> Result<()> {
        let Some(bg_index) = draw.bg_index else {
            return Ok(());
        };
        let cols = u32::from(draw.bg_cols);
        let rows = u32::from(draw.bg_rows);
        let cells = self.frame_bgs[bg_index].clone();
        if self.bg_texture.is_none() || cols > self.bg_capacity.0 || rows > self.bg_capacity.1 {
            bail!("cell-color bitmap was not prepared for the pane's {cols}x{rows} grid");
        }
        self.upload_bg_cells(command_list, cells.as_slice(), cols, rows, bg_index)?;

        let uv_max = [
            cols as f32 / self.bg_capacity.0.max(1) as f32,
            rows as f32 / self.bg_capacity.1.max(1) as f32,
        ];
        let instance = Instance {
            position: [0.0, 0.0],
            size: [
                cols as f32 * draw.cell_size[0],
                rows as f32 * draw.cell_size[1],
            ],
            uv: [0.0, 0.0, uv_max[0], uv_max[1]],
            color: [255, 255, 255, 255],
        };
        let frame = self.frame_index;
        while self.bg_quad_upload[frame].len() <= bg_index {
            let buffer = create_upload_buffer(&self.device, size_of::<Instance>() as u64)?;
            self.bg_quad_upload[frame].push(buffer);
        }
        let instance_upload = self.bg_quad_upload[frame][bg_index].clone();
        let mut mapped = std::ptr::null_mut();
        unsafe {
            instance_upload.Map(
                0,
                Some(&D3D12_RANGE { Begin: 0, End: 0 }),
                Some(&mut mapped),
            )
        }
        .context("failed to map the cell-color instance buffer")?;
        unsafe {
            std::ptr::copy_nonoverlapping(
                &instance as *const Instance as *const u8,
                mapped as *mut u8,
                size_of::<Instance>(),
            );
            instance_upload.Unmap(0, None);
        }

        let view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: unsafe { instance_upload.GetGPUVirtualAddress() },
            SizeInBytes: size_of::<Instance>() as u32,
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
        let gpu_handle = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: self.srv_gpu_start.ptr
                + u64::from(self.bg_srv_index) * u64::from(self.srv_descriptor_size),
        };
        unsafe {
            command_list.SetGraphicsRootSignature(&self.root_signature);
            command_list.SetPipelineState(&self.background_pipeline_state);
            command_list.SetDescriptorHeaps(&[Some(self.srv_heap.clone())]);
            command_list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            command_list.IASetVertexBuffers(0, Some(&[view]));
            command_list.RSSetViewports(&[viewport]);
            let scissor = padding
                .as_ref()
                .map_or(self.scissor, |padding| self.scissor_for(padding.rect));
            command_list.RSSetScissorRects(&[scissor]);
            command_list.SetGraphicsRootDescriptorTable(0, gpu_handle);
        }
        if let Some(padding) = padding {
            self.set_draw_constants(command_list, 5, opacity.to_bits());
            let grid = [
                u32::from(padding.extend_top) | (u32::from(padding.extend_bottom) << 1),
                draw.cell_size[0].to_bits(),
                draw.cell_size[1].to_bits(),
                cols,
                u32::from(padding.viewport_rows),
                padding.scroll_offset,
            ];
            unsafe {
                command_list.SetGraphicsRoot32BitConstants(
                    1,
                    grid.len() as u32,
                    grid.as_ptr().cast(),
                    7,
                );
            }
        } else {
            self.set_draw_constants(command_list, 4, opacity.to_bits());
        }
        unsafe { command_list.DrawInstanced(6, 1, 0, 0) };
        Ok(())
    }

    fn ensure_bg_texture(&mut self, cols: u32, rows: u32) -> Result<()> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if self.bg_capacity.0 >= cols && self.bg_capacity.1 >= rows && self.bg_texture.is_some() {
            return Ok(());
        }
        let width = cols.max(self.bg_capacity.0).next_power_of_two().max(1);
        let height = rows.max(self.bg_capacity.1).next_power_of_two().max(1);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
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
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                None,
                &mut resource,
            )
        }
        .context("failed to create the cell-color bitmap")?;
        let texture: ID3D12Resource =
            resource.context("cell-color bitmap creation returned no resource")?;
        let cpu_handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.srv_cpu_start.ptr
                + self.bg_srv_index as usize * self.srv_descriptor_size as usize,
        };
        unsafe {
            self.device
                .CreateShaderResourceView(&texture, None, cpu_handle);
        }
        self.bg_texture = Some(texture);
        self.bg_capacity = (width, height);
        Ok(())
    }

    fn upload_bg_cells(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        cells: &[[u8; 4]],
        cols: u32,
        rows: u32,
        pane: usize,
    ) -> Result<()> {
        let texture = self
            .bg_texture
            .as_ref()
            .context("cell-color bitmap is missing")?
            .clone();
        let row_pitch = align_to(cols as usize * 4, 256) as u32;
        let needed = u64::from(row_pitch) * u64::from(rows);
        let frame = self.frame_index;
        if self.bg_upload[frame].len() <= pane {
            self.bg_upload[frame].resize_with(pane + 1, || None);
            self.bg_upload_capacity[frame].resize(pane + 1, 0);
        }
        if self.bg_upload[frame][pane].is_none() || self.bg_upload_capacity[frame][pane] < needed {
            self.bg_upload[frame][pane] = Some(create_upload_buffer(&self.device, needed)?);
            self.bg_upload_capacity[frame][pane] = needed;
        }
        let upload = self.bg_upload[frame][pane]
            .as_ref()
            .context("cell-color upload buffer is missing")?
            .clone();
        let mut mapped = std::ptr::null_mut();
        unsafe {
            upload.Map(
                0,
                Some(&D3D12_RANGE { Begin: 0, End: 0 }),
                Some(&mut mapped),
            )
        }
        .context("failed to map the cell-color upload buffer")?;
        for y in 0..rows as usize {
            let source = &cells[y * cols as usize..][..cols as usize];
            let destination = unsafe { (mapped as *mut u8).add(y * row_pitch as usize) };
            unsafe {
                std::ptr::copy_nonoverlapping(
                    source.as_ptr() as *const u8,
                    destination,
                    source.len() * 4,
                );
            }
        }
        unsafe { upload.Unmap(0, None) };

        // Record both transitions in the same list so that it can be
        // discarded without changing the texture's state for the next frame.
        transition_resource(
            command_list,
            &texture,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );

        let mut destination = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(texture.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let mut source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(upload)),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: cols,
                        Height: rows,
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
        Ok(())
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

        self.bind_draw_state(command_list);
        unsafe {
            for batch in self.batches[range.clone()]
                .iter()
                .filter(|batch| include(batch.layer))
            {
                let (mode, descriptor, pipeline) = match batch.kind {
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
                        (mode, Some(gpu_handle), &self.pipeline_state)
                    }
                    BatchKind::Solid => (2u32, None, &self.pipeline_state),
                    BatchKind::OpaqueSolid => (2u32, None, &self.background_pipeline_state),
                };

                self.set_draw_constants(command_list, mode, 0);
                command_list.SetPipelineState(pipeline);
                if let Some(descriptor) = descriptor {
                    command_list.SetGraphicsRootDescriptorTable(0, descriptor);
                }
                command_list.DrawInstanced(6, batch.count, 0, batch.start);
            }
        }
    }

    fn bind_draw_state(&self, command_list: &ID3D12GraphicsCommandList) {
        let slot_bytes = self.instance_capacity * size_of::<Instance>();
        let used_bytes = (self.instances.len().max(1) * size_of::<Instance>()).min(slot_bytes);
        let view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: unsafe { self.instance_buffer.GetGPUVirtualAddress() }
                + (self.frame_index * slot_bytes) as u64,
            SizeInBytes: used_bytes as u32,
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
        }
    }

    fn set_draw_constants(
        &self,
        command_list: &ID3D12GraphicsCommandList,
        mode: u32,
        overlay_rgba: u32,
    ) {
        let constants = [
            self.position_scale[0].to_bits(),
            self.position_scale[1].to_bits(),
            mode,
            overlay_rgba,
            self.draw_origin[0].to_bits(),
            self.draw_origin[1].to_bits(),
            self.draw_scale.to_bits(),
        ];
        unsafe {
            command_list.SetGraphicsRoot32BitConstants(
                1,
                constants.len() as u32,
                constants.as_ptr() as *const c_void,
                0,
            );
        }
    }

    fn ensure_instance_capacity(&mut self, needed: usize) -> Result<()> {
        if needed <= self.instance_capacity {
            return Ok(());
        }
        let (buffer, capacity) = create_instance_buffer(&self.device, needed)?;
        let old = std::mem::replace(&mut self.instance_buffer, buffer);
        self.retired_instance_buffers.push(old);
        self.instance_capacity = capacity;
        self.instance_slots_current.fill(false);
        Ok(())
    }

    fn upload_instances(&self) -> Result<()> {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.instances.as_ptr() as *const u8,
                self.instances.len() * size_of::<Instance>(),
            )
        };
        let slot_bytes = self.instance_capacity * size_of::<Instance>();
        let offset = self.frame_index * slot_bytes;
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
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (mapped as *mut u8).add(offset),
                bytes.len(),
            );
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

/// Encode the background kind in A; shader mode 4 resolves the actual opacity.
const fn cell_background(color: RGB, explicit: bool, highlighted: bool) -> [u8; 4] {
    if highlighted {
        rgba(color, 255)
    } else if explicit {
        rgba(color, 1)
    } else {
        [0; 4]
    }
}

/// Style colors before inversion and selection, retaining an explicit background.
fn style_colors(
    state: &RenderState,
    colors: &ColorConfig,
    style: Style,
    raw: &PageCell,
) -> (RGB, Option<RGB>) {
    let bg = style.bg(raw, &state.colors.palette);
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

const fn cell_color(
    runtime: CellColorOverride,
    configured: Option<CellColor>,
    dynamic: CellColor,
) -> Option<CellColor> {
    match runtime {
        CellColorOverride::Default => configured,
        CellColorOverride::Rgb(rgb) => Some(CellColor::Rgb(rgb)),
        CellColorOverride::Dynamic => Some(dynamic),
    }
}

const fn rgba(color: RGB, alpha: u8) -> [u8; 4] {
    [color.r, color.g, color.b, alpha]
}

impl PaneGeometry {
    fn empty() -> Self {
        Self {
            rows: Vec::new(),
            bg_cells: Arc::default(),
            bg_row_count: 0,
            cols: 0,
            row_count: 0,
            cell_size: [1.0, 1.0],
            instances: Vec::new(),
            batches: Vec::new(),
            cursor: None,
        }
    }
}

fn assemble_pane_geometry(
    geometry: &mut PaneGeometry,
    cursor_items: &[(Layer, BatchKind, Instance)],
) {
    let mut builders: Vec<BatchBuilder> = Vec::new();
    for row in &geometry.rows {
        for &(layer, kind, instance) in &row.items {
            let index = builder_index(&mut builders, layer, kind);
            builders[index].instances.push(instance);
        }
    }
    for &(layer, kind, instance) in cursor_items {
        let index = builder_index(&mut builders, layer, kind);
        builders[index].instances.push(instance);
    }
    builders.sort_by_key(|builder| {
        (
            builder.layer as u8,
            match builder.kind {
                BatchKind::Atlas { kind, .. } => match kind {
                    AtlasKind::Alpha => 0u8,
                    AtlasKind::Color => 1u8,
                },
                BatchKind::Solid | BatchKind::OpaqueSolid => 2u8,
            },
            match builder.kind {
                BatchKind::Atlas { page, .. } => page,
                BatchKind::Solid | BatchKind::OpaqueSolid => 0,
            },
        )
    });

    geometry.instances.clear();
    geometry.batches.clear();
    for builder in builders {
        let start = geometry.instances.len() as u32;
        let count = builder.instances.len() as u32;
        if count == 0 {
            continue;
        }
        geometry.instances.extend_from_slice(&builder.instances);
        geometry.batches.push(Batch {
            layer: builder.layer,
            kind: builder.kind,
            start,
            count,
        });
    }
}

const fn solid_instance(position: [f32; 2], size: [f32; 2], color: [u8; 4]) -> Instance {
    Instance {
        position,
        size,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CellGlyphPaint {
    fg: [u8; 4],
    selected: bool,
    cursor_block: bool,
}

#[derive(Default)]
struct CellGlyphRun {
    text: String,
    start: usize,
    style: Style,
    paint: CellGlyphPaint,
}

impl CellGlyphRun {
    fn flush(
        &mut self,
        cache: &mut GlyphCache,
        [cell_width, baseline]: [f32; 2],
        items: &mut Vec<(Layer, BatchKind, Instance)>,
    ) {
        if self.text.is_empty() {
            return;
        }
        let style = crate::font::Attributes::from(self.style);
        let cell_x_offset = cache.metrics().cell_x_offset();
        if self.text.len() == 1
            && !cache.has_terminal_features()
            && let Some(glyph) =
                cache.simple_glyph_region(char::from(self.text.as_bytes()[0]), style)
        {
            push_simple_glyph(
                glyph,
                self.start as f32 * cell_width,
                baseline,
                glyph_x_offset(cell_x_offset, 1),
                self.paint.fg,
                items,
            );
            self.text.clear();
            return;
        }
        let anchor = [self.start as f32 * cell_width, baseline];
        // Printable ASCII is the common case. Cached runs skip face parsing
        // and shaping for text that has already been drawn.
        if let Some(runs) = cache.shape_ascii_cached(&self.text, style) {
            position_cell_run(
                cache,
                &runs,
                style,
                anchor,
                cell_width,
                self.paint.fg,
                items,
            );
        } else {
            let runs = cache.shape_terminal(&self.text, style);
            position_cell_run(
                cache,
                &runs,
                style,
                anchor,
                cell_width,
                self.paint.fg,
                items,
            );
        }
        self.text.clear();
    }
}

fn push_terminal_glyphs(
    cache: &mut GlyphCache,
    run: Option<&mut CellGlyphRun>,
    cell: &RenderCell<'_>,
    x: usize,
    [cell_width, baseline]: [f32; 2],
    paint: CellGlyphPaint,
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    if let Some(run) = run {
        // One byte per cell keeps HarfBuzz's cluster indices directly mapped
        // to grid columns. Wide cells and graphemes keep their cell shaper.
        let codepoint = cell.raw.codepoint();
        if (0x21..=0x7e).contains(&codepoint)
            && cell.raw.wide() == Wide::Narrow
            && cell.grapheme.is_empty()
        {
            if !run.text.is_empty()
                && (x != run.start + run.text.len()
                    || run.style != cell.style
                    || run.paint != paint)
            {
                run.flush(cache, [cell_width, baseline], items);
            }
            if run.text.is_empty() {
                run.start = x;
                run.style = cell.style;
                run.paint = paint;
            }
            run.text.push(char::from(codepoint as u8));
            return;
        }
        run.flush(cache, [cell_width, baseline], items);
    }
    push_cell_glyphs(
        cache,
        cell,
        [x as f32 * cell_width, baseline],
        cell_width,
        paint.fg,
        items,
    );
}

fn push_cell_glyphs(
    cache: &mut GlyphCache,
    cell: &RenderCell<'_>,
    [cell_origin_x, baseline]: [f32; 2],
    cell_width: f32,
    fg: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    if cell.raw.codepoint() == crate::terminal::kitty::graphics_unicode::PLACEHOLDER {
        return;
    }
    let style = crate::font::Attributes::from(cell.style);
    let metrics = *cache.metrics();
    let width_cells = if matches!(cell.raw.wide(), Wide::Wide) {
        2
    } else {
        1
    };
    // OSC 66 can store a naturally wide grapheme in one grid cell. Infer
    // that width override from the stored shape, including after reflow or
    // snapshot restore. Keep the entire glyph inside its assigned cell.
    let fit = cell.raw.wide() == Wide::Narrow && {
        use crate::terminal::unicode;
        let cp = cell.raw.codepoint();
        if cell.grapheme.is_empty() {
            cp > 0xff && unicode::width_standalone(cp) > 1
        } else {
            let mut cps = Vec::with_capacity(1 + cell.grapheme.len());
            cps.push(cp);
            cps.extend_from_slice(cell.grapheme);
            unicode::grapheme_width(&cps).width > 1
        }
    };
    // A fitted glyph is scaled to the full cell width, so it is already
    // centered and must not receive the adjustment offset again.
    let x_offset = if fit {
        0.0
    } else {
        glyph_x_offset(metrics.cell_x_offset(), width_cells)
    };

    // Fast path: one codepoint and no combining marks. The generic path below
    // builds a `Vec<ShapedRun>` and a `Vec<ShapedGlyph>` per cell; at 60 rows
    // by 200 columns that dominates a full repaint.
    if !fit
        && !cache.has_terminal_features()
        && cell.grapheme.is_empty()
        && let Some(ch) = char::from_u32(cell.raw.codepoint())
        && ch != '\0'
        && ch != ' '
        && let Some(glyph) = cache.simple_glyph_region(ch, style)
    {
        push_simple_glyph(glyph, cell_origin_x, baseline, x_offset, fg, items);
        return;
    }

    let runs = cell_shaped_runs(cache, cell);
    let first_instance = items.len();
    position_glyph_runs(
        |face, id| cache.glyph(face, id, style),
        &runs,
        [cell_origin_x, baseline],
        None,
        x_offset,
        fg,
        |kind, instance| {
            items.push((Layer::Text, kind, instance));
        },
    );
    if fit {
        let cells = &mut items[first_instance..];
        let left = cells.iter().fold(cell_origin_x, |left, (_, _, instance)| {
            left.min(instance.position[0])
        });
        let right = cells
            .iter()
            .fold(cell_origin_x + cell_width, |right, (_, _, instance)| {
                right.max(instance.position[0] + instance.size[0])
            });
        let scale = cell_width / (right - left);
        for (_, _, instance) in cells {
            instance.position[0] = cell_origin_x + (instance.position[0] - left) * scale;
            instance.size[0] *= scale;
        }
    }
}

fn push_simple_glyph(
    glyph: crate::font::SimpleGlyph,
    x: f32,
    baseline: f32,
    x_offset: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    items.push((
        Layer::Text,
        BatchKind::Atlas {
            kind: glyph.kind,
            page: glyph.page,
        },
        Instance {
            position: [
                x.round() + glyph.left + x_offset,
                baseline.round() - glyph.top,
            ],
            size: glyph.size,
            uv: glyph.uv,
            color,
        },
    ));
}

/// Scale glyph quads about the top-left of their grid allocation. Grid
/// backgrounds, selection, and cursor geometry remain at the original size.
fn scale_cell_glyphs(
    items: &mut [(Layer, BatchKind, Instance)],
    origin: [f32; 2],
    cell: [f32; 2],
    size: FractionalSize,
) {
    let scale = size.factor();
    let align = alignment(size);
    let target = [
        origin[0] + cell[0] * (1.0 - scale) * align[0],
        origin[1] + cell[1] * (1.0 - scale) * align[1],
    ];
    transform_glyphs(items, origin, target, [scale; 2]);
}

fn transform_glyphs(
    items: &mut [(Layer, BatchKind, Instance)],
    origin: [f32; 2],
    target: [f32; 2],
    scale: [f32; 2],
) {
    for (_, _, glyph) in items {
        for axis in 0..2 {
            glyph.position[axis] =
                target[axis] + (glyph.position[axis] - origin[axis]) * scale[axis];
            glyph.size[axis] *= scale[axis];
        }
    }
}

/// Position a shaped terminal run whose cluster indices are cell offsets.
fn position_cell_run(
    cache: &mut GlyphCache,
    runs: &[ShapedRun],
    style: crate::font::Attributes,
    anchor: [f32; 2],
    cell_width: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    let cell_x_offset = cache.metrics().cell_x_offset();
    position_glyph_runs(
        |face, id| cache.glyph(face, id, style),
        runs,
        anchor,
        Some(cell_width),
        cell_x_offset,
        color,
        |kind, instance| items.push((Layer::Text, kind, instance)),
    );
}

/// In grid mode, `x_offset` is applied per grid column and each glyph's span
/// is derived from its cluster; otherwise it is a fixed offset for the cell.
fn position_glyph_runs<'a>(
    mut glyph_region: impl FnMut(crate::font::FaceId, u16) -> Option<crate::font::AtlasRegion>,
    runs: impl IntoIterator<Item = &'a ShapedRun>,
    anchor: [f32; 2],
    grid_width: Option<f32>,
    x_offset: f32,
    color: [u8; 4],
    mut push: impl FnMut(BatchKind, Instance),
) {
    let [mut pen_x, baseline] = anchor;
    let mut cluster = None;
    let fixed_offset = x_offset;
    for run in runs {
        for (index, glyph) in run.glyphs.iter().enumerate() {
            if let Some(cell_width) = grid_width
                && cluster != Some(glyph.cluster)
            {
                cluster = Some(glyph.cluster);
                pen_x = anchor[0] + glyph.cluster as f32 * cell_width;
            }
            let offset = if grid_width.is_some() {
                // A ligature spans until the next cluster (or the end of the
                // shaped text); otherwise the caller supplies a fixed offset.
                let end = run.glyphs[index + 1..]
                    .iter()
                    .find(|next| next.cluster > glyph.cluster)
                    .map_or_else(
                        || u32::try_from(run.byte_range.end).unwrap_or(u32::MAX),
                        |next| next.cluster,
                    );
                glyph_x_offset(x_offset, end.saturating_sub(glyph.cluster).max(1))
            } else {
                fixed_offset
            };
            if let Some(region) = glyph_region(run.face, glyph.glyph_id) {
                push(
                    BatchKind::Atlas {
                        kind: region.kind,
                        page: region.page,
                    },
                    Instance {
                        position: [
                            (pen_x + glyph.x_offset).round() + region.left as f32 + offset,
                            (baseline - glyph.y_offset).round() - region.top as f32,
                        ],
                        size: [region.width as f32, region.height as f32],
                        uv: region.uv(),
                        color,
                    },
                );
            }
            pen_x += glyph.x_advance;
        }
    }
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

/// Bar cursor width in pixels.
const BAR_WIDTH: f32 = 2.0;
/// Underline cursor thickness in pixels.
const UNDERLINE_THICKNESS: f32 = 2.0;

#[derive(Clone, Copy, PartialEq)]
struct CursorState {
    bounds: [u16; 4],
    style: cursor::Style,
    color: [u8; 4],
    text_color: Option<CellColor>,
    cell_width: f32,
    cell_height: f32,
    /// Blink phase suppresses drawing while keeping trail geometry.
    hidden: bool,
}

impl CursorState {
    fn new(
        state: &RenderState,
        colors: &ColorConfig,
        [cell_width, cell_height]: [f32; 2],
        focused: bool,
    ) -> Option<Self> {
        if !focused || !state.cursor.visible {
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
                    let bg = bg.unwrap_or(state.colors.background);
                    color.resolve(fg, bg, style.inverse())
                })
        });
        let style = state.cursor.visual_style;
        let text_color = if style == cursor::Style::Block {
            cell_color(
                state.colors.cursor_text,
                colors.cursor_text,
                CellColor::CellBackground,
            )
        } else {
            None
        };
        let bounds = state.cursor.text_block.unwrap_or([
            x,
            viewport.y,
            x.saturating_add(width_cells),
            viewport.y.saturating_add(1),
        ]);
        Some(Self {
            bounds,
            style,
            color: rgba(color, unit_alpha(colors.cursor_opacity)),
            text_color,
            cell_width,
            cell_height,
            hidden: state.cursor.blinking && state.blink_hidden,
        })
    }

    fn is_block(&self) -> bool {
        self.style == cursor::Style::Block && !self.hidden
    }

    fn covers_row(&self, y: u32) -> bool {
        (u32::from(self.bounds[1])..u32::from(self.bounds[3])).contains(&y)
    }

    fn covers(&self, x: u32, y: u32) -> bool {
        self.covers_row(y) && (u32::from(self.bounds[0])..u32::from(self.bounds[2])).contains(&x)
    }

    /// The bounding rectangle of what [`Self::push_items`] draws.
    fn drawn(self) -> DrawnCursor {
        let [x, y, right, bottom] = self.grid_rect();
        let width = right - x;
        let height = bottom - y;
        let rect = match self.style {
            cursor::Style::Block | cursor::Style::BlockHollow => [x, y, right, bottom],
            cursor::Style::Bar => [x, y, x + BAR_WIDTH.min(width), bottom],
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                [x, bottom - thickness, right, bottom]
            }
        };
        DrawnCursor {
            rect,
            color: [self.color[0], self.color[1], self.color[2]],
        }
    }

    fn grid_rect(&self) -> [f32; 4] {
        let [left, top, right, bottom] = self.bounds.map(f32::from);
        [
            left * self.cell_width,
            top * self.cell_height,
            right * self.cell_width,
            bottom * self.cell_height,
        ]
    }

    fn push_items(&self, items: &mut Vec<(Layer, BatchKind, Instance)>) {
        if self.hidden {
            return;
        }
        let [x, y, right, bottom] = self.grid_rect();
        let width = right - x;
        let height = bottom - y;

        match self.style {
            cursor::Style::Block => {
                items.push((
                    Layer::Background,
                    BatchKind::Solid,
                    solid_instance([x, y], [width, height], self.color),
                ));
            }
            cursor::Style::BlockHollow => {
                let thickness = 1.0;
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [width, thickness], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y + height - thickness], [width, thickness], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [thickness, height], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x + width - thickness, y], [thickness, height], self.color),
                ));
            }
            cursor::Style::Bar => {
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [BAR_WIDTH.min(width), height], self.color),
                ));
            }
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y + height - thickness], [width, thickness], self.color),
                ));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn only_focused_panes_build_cursor_geometry() {
    use crate::terminal::render::CursorViewport;

    let mut state = RenderState::new();
    state.cursor.viewport = Some(CursorViewport {
        x: 1,
        y: 1,
        wide_tail: false,
    });
    let colors = ColorConfig::default();
    for focused in [true, false, true] {
        let cursor = CursorState::new(&state, &colors, [8.0, 16.0], focused);
        assert_eq!(
            cursor.is_some_and(|c| c.is_block() && c.covers(1, 1)),
            focused
        );
    }
}

#[cfg(test)]
#[test]
fn blinking_cursor_keeps_trail_geometry_but_skips_drawing() {
    use crate::terminal::render::CursorViewport;

    let mut state = RenderState::new();
    state.cursor.viewport = Some(CursorViewport {
        x: 1,
        y: 1,
        wide_tail: false,
    });
    state.cursor.blinking = true;
    let colors = ColorConfig::default();
    let visible = CursorState::new(&state, &colors, [8.0, 16.0], true).unwrap();
    let mut items = Vec::new();
    visible.push_items(&mut items);
    assert!(!items.is_empty());
    assert!(visible.is_block());

    state.blink_hidden = true;
    let hidden = CursorState::new(&state, &colors, [8.0, 16.0], true).unwrap();
    let mut items = Vec::new();
    hidden.push_items(&mut items);
    assert!(items.is_empty());
    assert!(!hidden.is_block());
    assert_eq!(hidden.drawn(), visible.drawn());
}

#[cfg(test)]
#[test]
fn blink_hidden_cursor_restores_cell_colors_and_preserves_trail_rect() {
    use crate::font::FontStack;
    use crate::terminal::ansi::CursorStyle;
    use crate::terminal::terminal::{Options, Terminal};

    let mut terminal = Terminal::init(Options {
        cols: 8,
        rows: 2,
        ..Options::default()
    })
    .unwrap();
    terminal.set_cursor_style(CursorStyle::BlinkingBlock);
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(b"A\x1b[1;1H", &mut terminal);
    let mut state = RenderState::new();
    state.update(&mut terminal);
    state.clean();
    let colors = ColorConfig {
        cursor_text: Some(CellColor::Rgb(RGB::new(10, 11, 12))),
        ..Default::default()
    };
    let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
    let mut geometry = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &colors,
        true,
        &mut Vec::new(),
        1.0,
        false,
    )
    .unwrap()
    .0;
    let glyph_color = |geometry: &PaneGeometry| {
        geometry.rows[0]
            .items
            .iter()
            .find(|(layer, _, _)| *layer == Layer::Text)
            .unwrap()
            .2
            .color
    };
    let cursor = geometry.cursor.unwrap();
    assert_eq!(glyph_color(&geometry), [10, 11, 12, 255]);

    state.blink_hidden = true;
    TextPipeline::fill_pane_geometry(
        &mut cache,
        &state,
        &colors,
        true,
        &mut geometry,
        &mut Vec::new(),
        false,
        1.0,
        false,
    )
    .unwrap();
    assert_eq!(glyph_color(&geometry), rgba(state.colors.foreground, 255));
    assert_eq!(geometry.cursor.unwrap().drawn(), cursor.drawn());
    let mut items = Vec::new();
    geometry.cursor.unwrap().push_items(&mut items);
    assert!(items.is_empty());

    state.blink_hidden = false;
    TextPipeline::fill_pane_geometry(
        &mut cache,
        &state,
        &colors,
        true,
        &mut geometry,
        &mut Vec::new(),
        false,
        1.0,
        false,
    )
    .unwrap();
    assert_eq!(glyph_color(&geometry), [10, 11, 12, 255]);
}

#[cfg(test)]
#[test]
fn cached_pane_updates_block_cursor_when_the_grid_is_clean() {
    use crate::font::FontStack;
    use crate::renderer::SurfaceRect;
    use crate::terminal::terminal::{Options, Terminal};

    let Some(device) = super::warp_device() else {
        return;
    };
    let mut text = TextPipeline::new(&device).unwrap();
    let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
    let mut terminal = Terminal::init(Options {
        cols: 10,
        rows: 3,
        ..Options::default()
    })
    .unwrap();
    // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(b"\x1b[2;2H\x1b[48;2;1;2;3mx", &mut terminal);
    let mut state = RenderState::new();
    let colors = ColorConfig {
        cursor_text: Some(CellColor::Rgb(RGB::new(10, 11, 12))),
        ..Default::default()
    };
    for (index, (row, col, dirty, rebuilt, sequence, glyph_color)) in [
        (1, 1, Dirty::Full, 3, b"".as_slice(), None),
        (1, 3, Dirty::False, 1, b"", None),
        (2, 2, Dirty::Partial, 2, b"", None),
        (2, 2, Dirty::False, 0, b"", None),
        (
            2,
            2,
            Dirty::False,
            1,
            b"\x1b]21;cursor_text=#445566\x07",
            Some([68, 85, 102, 255]),
        ),
        (
            2,
            2,
            Dirty::False,
            1,
            b"\x1b]21;cursor_text=\x07",
            Some([1, 2, 3, 255]),
        ),
        (
            2,
            2,
            Dirty::False,
            1,
            b"\x1b]21;cursor_text\x07",
            Some([10, 11, 12, 255]),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        terminal.set_cursor_pos(row, col);
        stream.next_slice_with(sequence, &mut terminal);
        state.update(&mut terminal);
        assert_eq!(state.dirty, dirty);
        let pane = PaneFrame {
            id: 1,
            viewport_generation: 0,
            state: &state,
            viewer: None,
            generation: index as u64,
            rect: SurfaceRect::default(),
            z_index: 0,
            floating: false,
            floating_opacity: None,
            backdrop_blur: 0.0,
            corner_radius: 0.0,
            border: [0.0; 4],
            shared: Default::default(),
            moving: false,
            opacity: 1.0,
            float_mix: 0.0,
            layout_size: [0, 0],
            font_size: None,
            font_scale: 1.0,
            font_origin: None,
            scroll_offset: 0,
            focused: true,
        };
        let build = text
            .build_frame(&mut cache, &[pane], &colors, 12.0, 1.0, 1.0, false)
            .unwrap();
        let draw = text.pane_draw(0);
        let cursor = draw.cursor.unwrap();
        let [width, height] = draw.cell_size;
        assert_eq!(
            cursor.rect,
            [
                (col - 1) as f32 * width,
                (row - 1) as f32 * height,
                col as f32 * width,
                row as f32 * height,
            ]
        );
        assert_eq!(build.rows_rebuilt, rebuilt);
        if let Some(expected) = glyph_color {
            let (_, _, glyph) = text.panes[0].geometry.rows[1]
                .items
                .iter()
                .find(|(layer, _, _)| *layer == Layer::Text)
                .unwrap();
            assert_eq!(glyph.color, expected);
        }
        state.clean();
    }
}

#[cfg(test)]
#[test]
fn osc_text_sizing_scales_and_aligns_glyphs_without_resizing_cells() {
    use crate::font::FontStack;
    use crate::terminal::terminal::{Options, Terminal};

    let mut terminal = Terminal::init(Options {
        cols: 10,
        rows: 3,
        ..Options::default()
    })
    .unwrap();
    // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(b"\x1b[41mA\x1b]66;n=1:d=2:h=1:v=2;A\x07A", &mut terminal);
    let mut state = RenderState::new();
    state.update(&mut terminal);
    let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
    cache.set_terminal_shaping(true, &[]);
    let (geometry, _) = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &ColorConfig::default(),
        false,
        &mut Vec::new(),
        1.0,
        false,
    )
    .unwrap();

    let [w, h] = geometry.cell_size;
    let mut glyphs = geometry.rows[0].items.clone();
    glyphs.sort_by(|a, b| a.2.position[0].total_cmp(&b.2.position[0]));
    let [(_, _, before), (_, _, scaled), (_, _, after)] = glyphs[..] else {
        panic!("expected three text glyphs");
    };
    assert_eq!(scaled.size, before.size.map(|size| size * 0.5));
    assert!(scaled.position[0] > before.position[0] + w);
    assert!(scaled.position[0] < w * 2.0);
    assert_eq!(scaled.position[1], h * 0.25 + before.position[1] * 0.5);
    assert_eq!(after.size, before.size);
    assert_eq!(
        after.position,
        [w * 2.0 + before.position[0], before.position[1]]
    );
    assert_eq!(geometry.bg_cells[..3], [geometry.bg_cells[0]; 3]);
    assert_ne!(geometry.bg_cells[0], [0; 4]);
}

#[cfg(test)]
#[test]
fn osc_text_sizing_draws_rows_after_the_anchor_scrolls_out() {
    use crate::font::FontStack;
    use crate::terminal::terminal::{Options, Terminal};

    let mut terminal = Terminal::init(Options {
        cols: 10,
        rows: 4,
        ..Options::default()
    })
    .unwrap();
    // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(b"\x1b[1;2H\x1b]66;s=3:w=1;M\x1b\\", &mut terminal);
    let mut state = RenderState::new();
    let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
    let colors = ColorConfig::default();
    let mut build = |state: &RenderState, focused| {
        TextPipeline::build_pane_geometry(
            &mut cache,
            state,
            &colors,
            focused,
            &mut Vec::new(),
            1.0,
            false,
        )
        .unwrap()
        .0
    };
    state.update(&mut terminal);
    let original = build(&state, false);
    let [w, h] = original.cell_size;
    assert!(!original.rows[1].items.is_empty());

    stream.next_slice_with(b"\x1b[4;1H\n\x1b[1;2H", &mut terminal);
    state.update(&mut terminal);
    let mut scrolled = build(&state, false);
    for (before, after) in original.rows[1..3].iter().zip(&scrolled.rows[..2]) {
        assert_eq!(before.items.len(), after.items.len());
        for ((_, _, old), (_, _, new)) in before.items.iter().zip(&after.items) {
            assert_eq!(new.position, [old.position[0], old.position[1] - h]);
            assert_eq!(new.size, old.size);
            assert_eq!(new.uv, old.uv);
        }
    }

    for (style, expected) in [
        (cursor::Style::Block, [w, 0.0, 4.0 * w, 2.0 * h]),
        (cursor::Style::Bar, [w, 0.0, w + BAR_WIDTH, 2.0 * h]),
        (
            cursor::Style::Underline,
            [w, 2.0 * h - UNDERLINE_THICKNESS, 4.0 * w, 2.0 * h],
        ),
    ] {
        state.cursor.visual_style = style;
        assert_eq!(build(&state, true).cursor.unwrap().drawn().rect, expected);
    }

    state.cursor.visual_style = cursor::Style::Block;
    state.clean();
    let repaint = |cache: &mut GlyphCache, state: &RenderState, geometry: &mut PaneGeometry| {
        TextPipeline::fill_pane_geometry(
            cache,
            state,
            &colors,
            true,
            geometry,
            &mut Vec::new(),
            false,
            1.0,
            false,
        )
        .unwrap()
    };
    assert_eq!(repaint(&mut cache, &state, &mut scrolled), 2);
    stream.next_slice_with(b"\x1b[4;1H", &mut terminal);
    state.update(&mut terminal);
    state.clean();
    assert_eq!(repaint(&mut cache, &state, &mut scrolled), 3);
}

#[cfg(test)]
#[test]
fn osc_text_sizing_clips_to_the_requested_rows_and_columns() {
    use crate::font::FontStack;
    use crate::terminal::terminal::{Options, Terminal};

    let mut terminal = Terminal::init(Options {
        cols: 12,
        rows: 4,
        ..Options::default()
    })
    .unwrap();
    // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(
        b"\x1b]66;s=3:w=1;M\x07\x1b[2;7H\x1b]66;s=3:w=1:x=1:y=1:c=1:r=1;M\x1b\\",
        &mut terminal,
    );
    let mut state = RenderState::new();
    state.update(&mut terminal);
    let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
    let (geometry, _) = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &ColorConfig::default(),
        false,
        &mut Vec::new(),
        1.0,
        false,
    )
    .unwrap();

    let [w, h] = geometry.cell_size;
    let row = &geometry.rows[1].items;
    assert_eq!(row.len(), 2);
    let mut expected = row[0].2;
    assert!(crate::renderer::text_sizing::clip_quad(
        &mut expected.position,
        &mut expected.size,
        &mut expected.uv,
        [w, h, w * 2.0, h * 2.0]
    ));
    let partial = row[1].2;
    assert_eq!(
        partial.position,
        [expected.position[0] + w * 5.0, expected.position[1]]
    );
    assert_eq!(partial.size, expected.size);
    for (a, b) in partial.uv.into_iter().zip(expected.uv) {
        assert!((a - b).abs() <= f32::EPSILON);
    }
    for y in [0, 2, 3] {
        assert!(
            geometry.rows[y]
                .items
                .iter()
                .all(|item| item.2.position[0] < w * 3.0)
        );
    }
}

#[cfg(test)]
#[test]
fn osc_selection_colors_update_only_the_cached_selected_row() {
    use crate::font::FontStack;
    use crate::terminal::{
        point::{Coordinate, Point},
        selection::Selection,
        terminal::{Options, Terminal},
    };

    let mut terminal = Terminal::init(Options {
        cols: 4,
        rows: 3,
        ..Options::default()
    })
    .unwrap();
    // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
    let mut stream = unsafe { terminal.vt_stream() };
    stream.next_slice_with(b"\x1b[2;1H\x1b[38;2;7;8;9;48;2;10;11;12;7mx", &mut terminal);
    let screen = terminal.screens.active_mut();
    let pin = screen
        .pages
        .pin(Point::Active(Coordinate { x: 0, y: 1 }))
        .unwrap();
    screen.select(Some(Selection::init(pin, pin, false)));

    let mut state = RenderState::new();
    let mut cache = GlyphCache::new(FontStack::load(None, 12.0).unwrap());
    let colors = ColorConfig {
        selection_background: Some(CellColor::Rgb(RGB::new(1, 2, 3))),
        selection_foreground: Some(CellColor::Rgb(RGB::new(4, 5, 6))),
        ..Default::default()
    };
    let mut uploads = Vec::new();
    state.update(&mut terminal);
    let (mut geometry, _) = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &colors,
        false,
        &mut uploads,
        1.0,
        false,
    )
    .unwrap();

    for (sequence, bg, fg) in [
        (
            b"\x1b]17;#112233\x1b\\\x1b]19;#445566\x1b\\".as_slice(),
            [17, 34, 51, 255],
            [68, 85, 102, 255],
        ),
        (
            b"\x1b]21;selection_background=;selection_foreground=\x07",
            [10, 11, 12, 255],
            [7, 8, 9, 255],
        ),
        (
            b"\x1b]117\x1b\\\x1b]119\x1b\\",
            [1, 2, 3, 255],
            [4, 5, 6, 255],
        ),
    ] {
        state.clean();
        stream.next_slice_with(sequence, &mut terminal);
        state.update(&mut terminal);
        let rebuilt = TextPipeline::patch_pane_geometry(
            &mut cache,
            &state,
            &colors,
            false,
            &mut geometry,
            &mut uploads,
            1.0,
            false,
        )
        .unwrap();
        assert_eq!(rebuilt, 1);
        assert_eq!(geometry.bg_cells[4], bg);
        assert_eq!(geometry.bg_cells[5], [0; 4]);
        let (_, _, glyph) = geometry.rows[1]
            .items
            .iter()
            .find(|(layer, _, _)| *layer == Layer::Text)
            .unwrap();
        assert_eq!(glyph.color, fg);
    }
}

#[cfg(test)]
#[test]
fn dirty_row_replaces_old_background_at_a_wide_wrap() {
    use crate::font::FontStack;
    use crate::terminal::{
        sgr::Attribute,
        terminal::{Options, Terminal},
    };

    let mut terminal = Terminal::init(Options {
        cols: 10,
        rows: 3,
        ..Options::default()
    })
    .unwrap();
    let mut state = RenderState::new();
    state.update(&mut terminal);
    let mut cache = GlyphCache::new(FontStack::load(None, 12.0).unwrap());
    let colors = ColorConfig::default();
    let mut uploads = Vec::new();
    let (mut geometry, _) = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &colors,
        false,
        &mut uploads,
        1.0,
        false,
    )
    .unwrap();
    assert!(geometry.bg_cells.is_empty());

    state.clean();
    terminal.set_cursor_pos(1, 10);
    terminal
        .set_attribute(Attribute::DirectColorBg(RGB::new(255, 0, 0)))
        .unwrap();
    terminal.print('x' as u32).unwrap();
    state.update(&mut terminal);
    TextPipeline::patch_pane_geometry(
        &mut cache,
        &state,
        &colors,
        false,
        &mut geometry,
        &mut uploads,
        1.0,
        false,
    )
    .unwrap();
    assert_eq!(geometry.bg_cells[9], [255, 0, 0, 1]);

    state.clean();
    terminal.set_cursor_pos(1, 10);
    terminal.set_attribute(Attribute::Unset).unwrap();
    terminal.print('界' as u32).unwrap();
    state.update(&mut terminal);
    let row = &state.row_data[state.row_data_range().start];
    assert_eq!(row.cell(9).unwrap().raw.wide(), Wide::SpacerHead);
    TextPipeline::patch_pane_geometry(
        &mut cache,
        &state,
        &colors,
        false,
        &mut geometry,
        &mut uploads,
        1.0,
        false,
    )
    .unwrap();
    assert!(geometry.bg_cells.is_empty());
}

#[cfg(test)]
#[test]
fn box_drawing_stays_opaque_and_joins_over_translucent_cells() {
    use crate::font::FontStack;
    use crate::terminal::{
        sgr::Attribute,
        terminal::{Options, Terminal},
    };

    let mut terminal = Terminal::init(Options {
        cols: 4,
        rows: 3,
        ..Options::default()
    })
    .unwrap();
    terminal
        .set_attribute(Attribute::DirectColorFg(RGB::new(51, 177, 255)))
        .unwrap();
    terminal
        .set_attribute(Attribute::DirectColorBg(RGB::new(24, 24, 24)))
        .unwrap();
    terminal.print('┃' as u32).unwrap();
    terminal.set_cursor_pos(2, 1);
    terminal.print('╹' as u32).unwrap();
    terminal.print('▀' as u32).unwrap();

    let mut state = RenderState::new();
    state.update(&mut terminal);
    let mut cache = GlyphCache::new(FontStack::load(None, 12.0).unwrap());
    let (geometry, _) = TextPipeline::build_pane_geometry(
        &mut cache,
        &state,
        &ColorConfig::default(),
        false,
        &mut Vec::new(),
        0.4,
        true,
    )
    .unwrap();

    let (_, stem_kind, stem) = geometry.rows[0].items[0];
    let [(_, cap_kind, cap), (_, fill_kind, fill)] = geometry.rows[1].items[..] else {
        panic!("expected a half-line and a block fill");
    };
    assert_eq!(stem_kind, BatchKind::Solid);
    assert_eq!(cap_kind, BatchKind::Solid);
    assert_eq!(stem.color, [51, 177, 255, 255]);
    assert_eq!(cap.color, stem.color);
    assert_eq!(cap.position[0], stem.position[0]);
    assert_eq!(cap.size[0], stem.size[0]);
    assert_eq!(cap.position[1], stem.position[1] + stem.size[1]);
    assert!(cap.size[1] < stem.size[1]);
    assert_eq!(fill_kind, BatchKind::OpaqueSolid);
    assert_eq!(fill.color, [20, 70, 102, 102]);
}

#[cfg(test)]
#[test]
fn text_shaders_compile_with_pane_draw_constants() {
    shader_bytecode!("text_vs", "vs_5_1").unwrap();
    shader_bytecode!("text_ps", "ps_5_1").unwrap();
}

#[cfg(test)]
mod alignment_tests {
    use super::*;
    use crate::font::{
        AtlasKind, AtlasRegion, FaceId, FontStack, GlyphCache, ShapedGlyph, ShapedRun,
    };
    use crate::terminal::terminal::{Options, Terminal};

    fn state_for(text: &str) -> RenderState {
        let mut terminal = Terminal::init(Options {
            cols: 8,
            rows: 2,
            ..Options::default()
        })
        .unwrap();
        // SAFETY: the terminal stays alive while the stream feeds it.
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice_with(text.as_bytes(), &mut terminal);
        let mut state = RenderState::new();
        state.update(&mut terminal);
        state
    }

    fn geometry_for(cache: &mut GlyphCache, text: &str) -> PaneGeometry {
        TextPipeline::build_pane_geometry(
            cache,
            &state_for(text),
            &ColorConfig::default(),
            false,
            &mut Vec::new(),
            1.0,
            false,
        )
        .unwrap()
        .0
    }

    #[test]
    fn adjusted_cell_width_offsets_runs_and_spanning_glyphs() {
        let region = AtlasRegion {
            page: 0,
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            left: 1,
            top: 1,
            kind: AtlasKind::Alpha,
        };
        let place = |run: &ShapedRun, grid_width: Option<f32>, x_offset: f32| {
            let mut positions = Vec::new();
            position_glyph_runs(
                |_, _| Some(region),
                std::iter::once(run),
                [0.0, 10.0],
                grid_width,
                x_offset,
                [255; 4],
                |_, instance| positions.push(instance.position),
            );
            positions
        };
        let glyph = |cluster, x_advance| ShapedGlyph {
            glyph_id: 1,
            cluster,
            x_advance,
            x_offset: 0.0,
            y_offset: 0.0,
        };
        let run = |byte_range, glyphs| ShapedRun {
            face: FaceId(0),
            byte_range,
            glyphs,
        };

        let regular = run(0..3, vec![glyph(0, 10.0), glyph(1, 10.0), glyph(2, 10.0)]);
        assert_eq!(
            place(&regular, Some(10.0), 1.0),
            [[2.0, 9.0], [12.0, 9.0], [22.0, 9.0]]
        );

        let ligature = run(0..3, vec![glyph(0, 20.0), glyph(2, 10.0)]);
        assert_eq!(place(&ligature, Some(10.0), 1.0), [[3.0, 9.0], [22.0, 9.0]]);

        let spanning = run(0..3, vec![glyph(0, 30.0)]);
        assert_eq!(place(&spanning, Some(10.0), 1.0), [[4.0, 9.0]]);

        let negative = run(0..2, vec![glyph(0, 10.0), glyph(1, 10.0)]);
        assert_eq!(
            place(&negative, Some(10.0), -0.5),
            [[0.0, 9.0], [10.0, 9.0]]
        );

        let wide = run(0..2, vec![glyph(0, 10.0), glyph(0, 3.0)]);
        assert_eq!(place(&wide, None, 2.0), [[3.0, 9.0], [13.0, 9.0]]);
    }

    #[test]
    fn simple_glyph_offset_is_applied_after_pixel_rounding() {
        let glyph = crate::font::SimpleGlyph {
            kind: AtlasKind::Alpha,
            page: 0,
            uv: [0.0, 0.0, 1.0, 1.0],
            size: [4.0, 4.0],
            left: 1.0,
            top: 1.0,
        };
        let position = |x_offset| {
            let mut items = Vec::new();
            push_simple_glyph(glyph, 10.0, 20.0, x_offset, [255; 4], &mut items);
            items[0].2.position
        };
        assert_eq!(position(0.0), [11.0, 19.0]);
        assert_eq!(position(2.0), [13.0, 19.0]);
    }

    #[test]
    fn adjusted_cell_width_centers_text_without_shifting_cell_art() {
        let mut config = crate::config::Config::default();
        config.load_str("[font.adjust]\ncell_width = '2'\n", None);
        assert!(config.diagnostics().is_empty());
        let options = crate::font::FaceOptions::from(&config.font);
        let mut adjusted =
            GlyphCache::new(FontStack::load_configured(None, 16.0, false, &options).unwrap());
        let mut plain = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
        plain.set_terminal_shaping(true, &[]);
        adjusted.set_terminal_shaping(true, &[]);
        let base_width = plain.metrics().cell_width as f32;
        let width = adjusted.metrics().cell_width as f32;
        let offset = adjusted.metrics().cell_x_offset();
        assert_eq!(width - base_width, 2.0);
        assert_eq!(offset, 1.0);

        let base = geometry_for(&mut plain, "AA─▀");
        let shifted = geometry_for(&mut adjusted, "AA─▀");
        let items = |geometry: &PaneGeometry, atlas: bool| {
            let mut items = geometry.rows[0]
                .items
                .iter()
                .filter(|(layer, kind, _)| {
                    *layer == Layer::Text && matches!(kind, BatchKind::Atlas { .. }) == atlas
                })
                .map(|(_, _, instance)| *instance)
                .collect::<Vec<_>>();
            items.sort_by(|a, b| a.position[0].total_cmp(&b.position[0]));
            items
        };
        let base_glyphs = items(&base, true);
        let shifted_glyphs = items(&shifted, true);
        assert_eq!(base_glyphs.len(), 2);
        assert_eq!(shifted_glyphs.len(), 2);
        assert_eq!(
            shifted_glyphs[0].position[0],
            base_glyphs[0].position[0] + offset
        );
        assert_eq!(
            shifted_glyphs[1].position[0] - shifted_glyphs[0].position[0],
            width
        );
        let base_art = items(&base, false);
        let shifted_art = items(&shifted, false);
        assert_eq!(base_art.len(), 2);
        assert_eq!(shifted_art.len(), 2);
        assert_eq!(shifted_art[0].position[0], 2.0 * width);
        assert_eq!(shifted_art[0].size[0], width);
        assert_eq!(shifted_art[1].position[0], 3.0 * width);
        assert_eq!(shifted_art[1].size[0], width);

        let base = geometry_for(&mut plain, "界");
        let shifted = geometry_for(&mut adjusted, "界");
        let position = |geometry: &PaneGeometry| {
            geometry.rows[0]
                .items
                .iter()
                .find_map(|(layer, kind, instance)| {
                    (*layer == Layer::Text && matches!(kind, BatchKind::Atlas { .. }))
                        .then_some(instance.position[0])
                })
        };
        if let (Some(base_x), Some(shifted_x)) = (position(&base), position(&shifted)) {
            assert_eq!(shifted_x, base_x + 2.0 * offset);
        }
    }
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
                    Num32BitValues: 13,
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
    let samplers = [
        sampler,
        D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            ShaderRegister: 1,
            ..sampler
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: samplers.len() as u32,
        pStaticSamplers: samplers.as_ptr(),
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
    blend_enabled: bool,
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
        BlendEnable: blend_enabled.into(),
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

    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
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
    let pipeline = unsafe { device.CreateGraphicsPipelineState(&desc) };
    // The descriptor owns a cloned COM reference even when creation fails.
    // SAFETY: the call has returned and this is the only drop of the field.
    unsafe { ManuallyDrop::drop(&mut desc.pRootSignature) };
    pipeline.context("failed to create the text pipeline state")
}

const fn input_element(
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
    // `requested` is the per-frame capacity; reserve one slot per frame in
    // flight so a new frame cannot overwrite instances still being drawn.
    let slot_bytes = align_to(
        requested
            .max(INITIAL_INSTANCE_CAPACITY)
            .saturating_mul(size_of::<Instance>()),
        64 * 1024,
    );
    let size = (slot_bytes as u64).saturating_mul(super::FRAME_COUNT as u64);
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
    let capacity = (slot_bytes / size_of::<Instance>()).max(1);
    Ok((
        resource.context("instance buffer creation returned no resource")?,
        capacity,
    ))
}

pub(super) fn create_upload_buffer(device: &ID3D12Device, size: u64) -> Result<ID3D12Resource> {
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
    .context("failed to create an upload buffer")?;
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

fn collect_atlas_damage(pending: &mut Vec<(AtlasKind, u32, DirtyRegion)>, cache: &mut GlyphCache) {
    for (kind, page, region) in cache.take_dirty() {
        if let Some((_, _, dirty)) = pending
            .iter_mut()
            .find(|(k, p, _)| *k == kind && *p == page)
        {
            *dirty = dirty.union(region);
        } else {
            pending.push((kind, page, region));
        }
    }
}

const fn align_to(value: usize, alignment: usize) -> usize {
    (value + alignment - 1) & !(alignment - 1)
}
