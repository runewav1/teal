//! Windows renderer: Direct3D 12 drawing, DXGI presentation, and DirectComposition.

// Built-ins share their bytecode across pipeline variants. Debug builds and
// cross-builds without the Windows compiler DLL still use the HLSL sources.
macro_rules! shader_bytecode {
    ($name:literal, $profile:literal $(, $header:literal)?) => {{
        #[cfg(teal_embedded_shaders)]
        {
            let bytes: &'static [u8] = include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".dxbc"));
            Ok::<_, anyhow::Error>(std::borrow::Cow::Borrowed(bytes))
        }
        #[cfg(not(teal_embedded_shaders))]
        {
            $crate::renderer::win::shader::compile(
                concat!($(include_str!($header), "\n",)? include_str!(concat!("shaders/", $name, ".hlsl"))),
                windows::core::s!($profile),
                cfg!(debug_assertions),
            ).map(std::borrow::Cow::<'static, [u8]>::Owned)
        }
    }};
}

mod acrylic;
mod composite;
mod image;
mod quad;
mod shader;
mod text;
mod trail;

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER, D3D12CreateDevice,
    D3D12GetDebugInterface, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Debug, ID3D12DescriptorHeap, ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_ERROR_WAS_STILL_DRAWING, DXGI_PRESENT_DO_NOT_WAIT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGIOutput,
    IDXGISwapChain3,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{BOOL, IUnknown, Interface, PCWSTR};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::font::{FontStack, GlyphCache};
use crate::renderer::cursor_trail::{
    CursorTrail, CursorTrailOptions, TrailFrame, TrailQuad, Wakeup,
};
use crate::renderer::effects::RoundedMask;
use crate::renderer::{
    BackdropOptions, GridFit, Insets, PaneFrame, RendererConfig, SurfaceRect, TabBarFrame,
};
use crate::terminal::render::{ImageLayer, RenderState};

use self::acrylic::Backdrop;
use self::composite::{CompositeEffect, Compositor};
use self::image::{FrameImages, ImageDraws, ImagePipeline};
use self::quad::Pipeline;
use self::text::{BackgroundPadding, FrameBuild, TextPipeline};
use self::trail::TrailPipeline;

pub(super) use acrylic::apply_env_overrides as apply_backdrop_env_overrides;

const FRAME_COUNT: usize = 3;
/// Animation frame interval until the host reports the display refresh rate.
const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// How often `TEAL_RENDER_DEBUG` prints a render summary.
const RENDER_STATS_INTERVAL: Duration = Duration::from_secs(2);

/// Per-frame values shared by every pane in a frame.
#[derive(Clone, Copy)]
struct FrameParams {
    clear_rgb: [u8; 3],
    opacity: f32,
    now: Instant,
}

/// Counters printed periodically by `TEAL_RENDER_DEBUG`.
///
/// Per-frame printing would dominate the cost being measured, so values are
/// accumulated and summarized at [`RENDER_STATS_INTERVAL`] while frames are
/// being drawn. An idle window draws no frames and prints nothing.
#[derive(Default)]
struct RenderStats {
    frames: u64,
    rebuilt_frames: u64,
    panes_rebuilt: u64,
    rows_rebuilt: u64,
    instances_uploaded: u64,
    bytes_uploaded: u64,
    /// Time spent waiting for the frame whose resources are being reused.
    wait_ns: u64,
    /// Cell geometry build plus instance upload.
    build_ns: u64,
    /// Per-cell walk inside the build.
    geom_ns: u64,
    /// Copying pane instances into the frame.
    assemble_ns: u64,
    /// Uploading the instance buffer.
    upload_ns: u64,
    /// Cell-color bitmap preparation.
    bg_ns: u64,
    /// Command-list recording for draws, barriers, and atlas uploads.
    draw_ns: u64,
    /// Command-list submission and `Present`.
    submit_ns: u64,
    /// Whole `present_panes` call, including the wait.
    total_ns: u64,
    /// Time the host spent draining PTY and IO events.
    drain_ns: u64,
    /// Time the host spent capturing terminal snapshots at redraw.
    snapshot_ns: u64,
}

/// Per-back-buffer resources for one frame in flight.
///
/// A command allocator and its command list can only be reset after the GPU
/// has finished the frame that used them, so each swap-chain buffer owns one.
struct FrameResources {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    base: ID3D12CommandList,
    /// Atlas uploads referenced by the list during recording and GPU execution.
    atlas_uploads: Vec<ID3D12Resource>,
    images: FrameImages,
}

/// Tracks only signals confirmed by the queue. A failed signal does not
/// undo the command-list submission that preceded it.
#[derive(Default)]
struct FrameFences {
    queued: u64,
    slots: [u64; FRAME_COUNT],
    unfenced: Option<usize>,
}

impl FrameFences {
    fn submitted(&mut self, index: usize) {
        debug_assert!(self.unfenced.is_none());
        self.unfenced = Some(index);
    }

    fn signal_pending(&mut self, signal: impl FnOnce(u64) -> Result<()>) -> Result<()> {
        let Some(index) = self.unfenced else {
            return Ok(());
        };
        let value = self.queued + 1;
        if value == u64::MAX {
            bail!("Direct3D 12 frame fence exhausted");
        }
        signal(value)?;
        self.queued = value;
        self.slots[index] = value;
        self.unfenced = None;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn failed_frame_signal_is_retried_without_publishing_it() {
    let mut fences = FrameFences::default();
    fences.submitted(0);
    fences
        .signal_pending(|value| {
            assert_eq!(value, 1);
            Ok(())
        })
        .unwrap();

    fences.submitted(0);
    for _ in 0..2 {
        let result = fences.signal_pending(|value| {
            assert_eq!(value, 2);
            bail!("injected queue signal failure");
        });
        assert!(result.is_err());
        assert_eq!(fences.queued, 1);
        assert_eq!(fences.slots, [1, 0, 0]);
        assert_eq!(fences.unfenced, Some(0));
    }

    fences
        .signal_pending(|value| {
            assert_eq!(value, 2);
            Ok(())
        })
        .unwrap();
    assert_eq!(fences.queued, 2);
    assert_eq!(fences.slots, [2, 0, 0]);
    assert_eq!(fences.unfenced, None);
    fences.signal_pending(|_| unreachable!()).unwrap();
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TrailView {
    pane_id: u64,
    rect: SurfaceRect,
    viewport_generation: u64,
}

pub struct Renderer {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    factory: IDXGIFactory4,
    hwnd: HWND,
    /// Created for the window; `None` only during `set_backdrop` transitions.
    swap_chain: Option<IDXGISwapChain3>,
    /// Must be dropped before `swap_chain`; it holds a DComp reference to it.
    backdrop: Option<Backdrop>,
    options: BackdropOptions,
    rtv_heap: ID3D12DescriptorHeap,
    rtv_descriptor_size: u32,
    back_buffers: Vec<ID3D12Resource>,
    rtv_handles: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    buffer_states: Vec<D3D12_RESOURCE_STATES>,
    /// Per-frame allocator, list, fence, and upload keepalives.
    frames: Vec<FrameResources>,
    /// Alias for the frame currently being recorded.
    command_list: ID3D12GraphicsCommandList,
    /// Alias for the base interface of [`Self::command_list`].
    command_list_base: ID3D12CommandList,
    fence: ID3D12Fence,
    frame_fences: FrameFences,
    fence_event: HANDLE,
    text: TextPipeline,
    images: ImagePipeline,
    glyph_cache: GlyphCache,
    /// Grid metrics for the configured font, independent of whichever pane
    /// font size was last selected in the shared shaping cache.
    default_cell: (u32, u32),
    cursor_trail: CursorTrail,
    trail_view: Option<TrailView>,
    hopping_trail: bool,
    trail: TrailPipeline,
    compositor: Option<Compositor>,
    composite_pipeline: Option<Pipeline>,
    layer_pipeline: Option<Pipeline>,
    blur_pipeline: Option<Pipeline>,
    /// Render generation the text instances were last built from; `None`
    /// forces a rebuild.
    built_generation: Option<u64>,
    /// Print periodic render statistics (`TEAL_RENDER_DEBUG=1`).
    render_debug: bool,
    render_stats: RenderStats,
    render_stats_at: Option<Instant>,
    last_frame_at: Option<Instant>,
    frame_interval: Duration,
    config: RendererConfig,
    /// Padding in physical pixels, recomputed whenever the layout changes.
    padding: Insets,
    scale_factor: f32,
    width: u32,
    height: u32,
}

impl Renderer {
    pub(crate) const SUPPORTS_PANE_SWAP: bool = true;

    /// Seed the opaque HWND's redirection surface while DX12 is starting.
    pub(crate) fn show_startup_background(window: &Window, [r, g, b]: [u8; 3]) {
        use windows::Win32::Foundation::{COLORREF, RECT};
        use windows::Win32::Graphics::Gdi::{
            DC_BRUSH, FillRect, GdiFlush, GetDC, GetStockObject, HBRUSH, ReleaseDC, SetDCBrushColor,
        };
        use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

        let Ok(hwnd) = win32_hwnd(window) else {
            return;
        };
        // This path runs on the window thread, before the swap chain exists.
        // The stock brush is shared; the acquired DC is released on this thread.
        unsafe {
            let dc = GetDC(Some(hwnd));
            if dc.is_invalid() {
                return;
            }
            window.set_visible(true);
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                let rgb = u32::from_le_bytes([r, g, b, 0]);
                SetDCBrushColor(dc, COLORREF(rgb));
                FillRect(dc, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
                let _ = GdiFlush();
            }
            ReleaseDC(Some(hwnd), dc);
        }
    }

    pub fn new(window: &Window) -> Result<Self> {
        Self::new_with(window, BackdropOptions::from_env())
    }

    /// Create the renderer with explicit backdrop options.
    ///
    /// The host builds these from [`crate::config::Config`] via
    /// [`BackdropOptions::from_config`]. The window must already have been
    /// created with `WS_EX_NOREDIRECTIONBITMAP` when the backdrop is enabled.
    pub fn new_with(window: &Window, options: BackdropOptions) -> Result<Self> {
        Self::new_configured(window, options, RendererConfig::default())
    }

    /// Create the renderer with backdrop and text/layout configuration.
    ///
    /// This is [`Self::new_with`] plus the font family, font size, and window
    /// padding consumed from the loaded configuration.
    pub fn new_configured(
        window: &Window,
        options: BackdropOptions,
        config: RendererConfig,
    ) -> Result<Self> {
        Self::new_configured_with_grid(window, options, config, |_, _| Ok(()))
            .map(|(renderer, ())| renderer)
    }

    /// Give the host the configured grid metrics before allocating GPU resources.
    pub(crate) fn new_configured_with_grid<T>(
        window: &Window,
        options: BackdropOptions,
        config: RendererConfig,
        start: impl FnOnce((u32, u32), super::Insets) -> Result<T>,
    ) -> Result<(Self, T)> {
        let scale_factor = window.scale_factor() as f32;
        let font_px = super::raster_font_px(config.font_size, scale_factor);
        let font_stack = FontStack::load_configured(
            config.font_family.as_deref(),
            font_px,
            config.font_ligatures,
            &config.font_faces,
        )
        .context("failed to load a terminal font")?;
        let mut glyph_cache = GlyphCache::with_hinting(font_stack, config.font_hinting);
        glyph_cache.set_terminal_shaping(config.font_ligatures, &config.font_features);
        let metrics = glyph_cache.metrics();
        let default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        let padding = config.padding.scaled(scale_factor);
        let startup = start(default_cell, padding)?;

        let debug = std::env::var_os("TEAL_DX12_DEBUG").is_some();
        enable_debug_layer(debug);

        let factory_flags = if debug {
            DXGI_CREATE_FACTORY_DEBUG
        } else {
            DXGI_CREATE_FACTORY_FLAGS(0)
        };
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(factory_flags) }
            .context("failed to create the DXGI factory")?;

        let mut device = None;
        unsafe { D3D12CreateDevice(None::<&IUnknown>, D3D_FEATURE_LEVEL_11_0, &mut device) }
            .context("failed to create the Direct3D 12 device")?;
        let device: ID3D12Device = device.context("D3D12CreateDevice did not return a device")?;

        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: 0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }
            .context("failed to create the Direct3D 12 command queue")?;

        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let hwnd = win32_hwnd(window)?;
        let options = options.normalized();
        if debug {
            eprintln!(
                "teal: initial surface {width}x{height} (scale factor {})",
                window.scale_factor()
            );
        }
        let (swap_chain, backdrop) =
            create_surface(&factory, &queue, hwnd, width, height, options)?;

        let rtv_heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: FRAME_COUNT as u32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        let rtv_heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&rtv_heap_desc) }
            .context("failed to create the render target descriptor heap")?;
        let rtv_descriptor_size =
            unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) };

        let (back_buffers, rtv_handles) =
            create_back_buffers(&device, &swap_chain, &rtv_heap, rtv_descriptor_size)?;

        // One allocator/list per back buffer so the CPU can record a frame
        // while up to two earlier frames are still on the GPU.
        let mut frames = Vec::with_capacity(FRAME_COUNT);
        for _ in 0..FRAME_COUNT {
            let allocator: ID3D12CommandAllocator =
                unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
                    .context("failed to create the command allocator")?;
            let list: ID3D12GraphicsCommandList = unsafe {
                device.CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None::<&ID3D12PipelineState>,
                )
            }
            .context("failed to create the command list")?;
            unsafe { list.Close() }.context("failed to close the command list")?;
            let base: ID3D12CommandList = list
                .cast()
                .context("failed to obtain the base command list interface")?;
            frames.push(FrameResources {
                allocator,
                list,
                base,
                atlas_uploads: Vec::new(),
                images: FrameImages::default(),
            });
        }
        let command_list = frames[0].list.clone();
        let command_list_base = frames[0].base.clone();

        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .context("failed to create the frame fence")?;
        let fence_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("failed to create the frame fence event")?;

        let mut text = TextPipeline::new(&device)?;
        text.set_viewport(width, height);
        // Development override: compare against an uncached frame.
        let cache_enabled = std::env::var_os("TEAL_RENDER_CACHE").is_none_or(|value| {
            !matches!(
                value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        text.set_cache_enabled(cache_enabled);
        let mut trail = TrailPipeline::new(&device);
        trail.set_viewport(width, height);
        let mut cursor_trail = CursorTrail::new(config.cursor_trail.with_env_overrides());
        cursor_trail.set_reduced_motion(os_reduced_motion());

        let renderer = Self {
            device,
            queue,
            factory,
            hwnd,
            swap_chain: Some(swap_chain),
            backdrop,
            options,
            rtv_heap,
            rtv_descriptor_size,
            back_buffers,
            rtv_handles,
            buffer_states: vec![D3D12_RESOURCE_STATE_COMMON; FRAME_COUNT],
            frames,
            command_list,
            command_list_base,
            fence,
            frame_fences: FrameFences::default(),
            fence_event,
            text,
            images: ImagePipeline::default(),
            glyph_cache,
            default_cell,
            cursor_trail,
            trail_view: None,
            hopping_trail: false,
            trail,
            compositor: None,
            composite_pipeline: None,
            layer_pipeline: None,
            blur_pipeline: None,
            built_generation: None,
            render_debug: std::env::var_os("TEAL_RENDER_DEBUG").is_some(),
            render_stats: RenderStats::default(),
            render_stats_at: None,
            last_frame_at: None,
            frame_interval: DEFAULT_FRAME_INTERVAL,
            config,
            padding,
            scale_factor,
            width,
            height,
        };
        Ok((renderer, startup))
    }

    /// Replace the cursor trail configuration. Takes effect on the next
    /// frame; in-flight motion continues unless the trail is disabled.
    ///
    /// The trail also stays off while Windows' "Show animations in Windows"
    /// setting is off, which is re-read here.
    pub fn set_cursor_trail(&mut self, options: CursorTrailOptions) {
        if self.hopping_trail && !options.terminal_hopping {
            self.reset_cursor_trail();
        }
        self.cursor_trail.set_options(options);
        self.cursor_trail.set_reduced_motion(os_reduced_motion());
    }

    /// The current cursor trail configuration.
    pub const fn cursor_trail(&self) -> &CursorTrailOptions {
        self.cursor_trail.options()
    }

    /// Drop any in-flight cursor trail, for example after a viewport scroll
    /// so the trail does not animate across the scroll.
    pub const fn reset_cursor_trail(&mut self) {
        self.hopping_trail = false;
        self.cursor_trail.reset();
    }

    /// Set the animation frame interval, normally from the display refresh
    /// rate.
    pub const fn set_frame_interval(&mut self, interval: Duration) {
        if !interval.is_zero() {
            self.frame_interval = interval;
        }
    }

    /// Display refresh interval used to pace content and animation frames.
    pub const fn frame_interval(&self) -> Duration {
        self.frame_interval
    }

    /// Record the host's PTY drain time for `TEAL_RENDER_DEBUG`.
    pub fn record_drain(&mut self, duration: Duration) {
        self.render_stats.drain_ns += duration.as_nanos() as u64;
    }

    /// Record the host's frame-time snapshot cost for `TEAL_RENDER_DEBUG`.
    pub(crate) fn record_snapshot(&mut self, duration: Duration) {
        self.render_stats.snapshot_ns += duration.as_nanos() as u64;
    }

    /// Earliest time a content frame should present after the last Present.
    ///
    /// Used by the host to coalesce PTY-driven redraws to the monitor refresh
    /// rate under output floods.
    pub fn next_content_frame_at(&self) -> Instant {
        self.last_frame_at
            .map_or_else(Instant::now, |last| last + self.frame_interval)
    }

    /// When the host should redraw for an animation. A past deadline is due.
    pub fn next_frame_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        match self.cursor_trail.next_wakeup(now)? {
            Wakeup::Frame => Some(
                self.last_frame_at
                    .map_or(now, |last| last + self.frame_interval),
            ),
            Wakeup::At(at) => Some(at),
        }
    }

    /// Cell dimensions in physical pixels.
    pub const fn cell_size(&self) -> (u32, u32) {
        self.default_cell
    }

    /// Padding between the surface edge and the grid, in whole physical
    /// pixels so glyphs stay pixel-aligned.
    pub const fn padding_insets(&self) -> Insets {
        self.padding
    }

    /// Legacy uniform padding accessor.
    ///
    /// New callers should use [`Self::padding_insets`] so asymmetric
    /// `window-padding-x`/`window-padding-y` values are honored.
    pub const fn padding(&self) -> u32 {
        self.padding.left
    }

    /// Grid dimensions that fit the given surface size.
    pub fn grid_size(&self, width: u32, height: u32) -> (u16, u16) {
        self.grid_size_in(SurfaceRect {
            x: 0,
            y: 0,
            width,
            height,
        })
    }

    /// Grid dimensions that fit inside a pane rectangle, honoring padding.
    pub fn grid_size_in(&self, rect: SurfaceRect) -> (u16, u16) {
        self.grid_size_with_cell(rect, self.cell_size())
    }

    pub(crate) fn cell_size_for_font(&self, size: f32) -> Result<(u32, u32)> {
        let metrics = self
            .glyph_cache
            .stack()
            .metrics_at(super::raster_font_px(size, self.scale_factor))?;
        Ok((metrics.cell_width.max(1), metrics.cell_height.max(1)))
    }

    /// Reclaim cold glyphs between frames or before changing font sizes.
    pub(crate) fn prepare_pane_font_change(&mut self) -> Result<()> {
        if self.glyph_cache.atlas_near_capacity() {
            // The last submitted frame may still sample these descriptors.
            self.wait_for_all_frames()?;
            self.glyph_cache.clear_glyphs();
            self.text.invalidate_atlas_geometry();
            self.built_generation = None;
        }
        Ok(())
    }

    pub(crate) fn grid_size_with_cell(&self, rect: SurfaceRect, cell: (u32, u32)) -> (u16, u16) {
        self.grid_fit(rect, cell).grid_size()
    }

    pub(crate) fn grid_fit(&self, rect: SurfaceRect, cell: (u32, u32)) -> GridFit {
        GridFit {
            shared: Insets::default(),
            rect,
            padding: self.padding,
            balance: self.config.padding_balance,
            cell,
        }
    }

    /// The configured font size in logical pixels.
    pub const fn font_size(&self) -> f32 {
        self.config.font_size
    }

    /// Change the font size in logical pixels, reusing size-keyed glyphs.
    ///
    /// The caller should read [`Self::cell_size`] afterwards, forward the new
    /// cell geometry to the terminal session, and recompute the grid.
    pub fn set_font_size(&mut self, size: f32) -> Result<()> {
        let size = if size.is_finite() {
            size.clamp(1.0, 255.0)
        } else {
            self.config.font_size
        };
        let px = super::raster_font_px(size, self.scale_factor);
        self.prepare_pane_font_change()?;
        self.glyph_cache
            .select_size(px)
            .context("failed to change the font size")?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.config.font_size = size;
        self.built_generation = None;
        self.text.invalidate_geometry();
        Ok(())
    }

    /// Apply a new text and layout configuration.
    ///
    /// A family change reloads the stack. Size changes reuse the loaded faces
    /// and size-keyed atlas. Padding changes apply on the next frame.
    pub fn apply_config(&mut self, config: RendererConfig) -> Result<()> {
        let font_px = super::raster_font_px(config.font_size, self.scale_factor);
        let family_changed = config.font_family != self.config.font_family
            || config.font_faces != self.config.font_faces;
        let size_changed =
            (font_px - super::raster_font_px(self.config.font_size, self.scale_factor)).abs()
                > f32::EPSILON;
        let hinting_changed = config.font_hinting != self.config.font_hinting;
        if family_changed {
            let stack = FontStack::load_configured(
                config.font_family.as_deref(),
                font_px,
                config.font_ligatures,
                &config.font_faces,
            )
            .context("failed to reload the terminal font")?;
            self.wait_for_all_frames()?;
            self.glyph_cache = GlyphCache::with_hinting(stack, config.font_hinting);
            self.text.invalidate_atlas_geometry();
        } else {
            if hinting_changed {
                self.wait_for_all_frames()?;
            } else if size_changed {
                self.prepare_pane_font_change()?;
            }
            if size_changed {
                self.glyph_cache.select_size(font_px)?;
            }
            if hinting_changed {
                self.glyph_cache.set_hinting(config.font_hinting);
                self.text.invalidate_atlas_geometry();
            }
        }
        if family_changed || size_changed {
            let metrics = self.glyph_cache.metrics();
            self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        }
        if family_changed
            || config.font_ligatures != self.config.font_ligatures
            || config.font_features != self.config.font_features
        {
            self.glyph_cache
                .set_terminal_shaping(config.font_ligatures, &config.font_features);
        }
        // Turning ligatures on at runtime re-runs the loader's diagnostic
        // (without reloading or substituting the font), mirroring Linux.
        if config.font_ligatures != self.config.font_ligatures && config.font_ligatures {
            self.glyph_cache.stack().warn_if_missing_ligatures();
        }
        self.padding = config.padding.scaled(self.scale_factor);
        self.set_cursor_trail(config.cursor_trail.with_env_overrides());
        self.config = config;
        self.built_generation = None;
        // Padding and colors change every pane's instances, and a font change
        // replaces the atlas, so no cached geometry survives.
        self.text.invalidate_geometry();
        Ok(())
    }

    /// Fit existing panes with the font metrics and padding at the new DPI.
    pub(crate) fn set_scale_factor(&mut self, scale: f32) -> Result<bool> {
        if scale == self.scale_factor {
            return Ok(false);
        }
        self.prepare_pane_font_change()?;
        self.glyph_cache
            .select_size(super::raster_font_px(self.config.font_size, scale))?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.scale_factor = scale;
        self.padding = self.config.padding.scaled(scale);
        self.text.invalidate_geometry();
        self.built_generation = None;
        self.reset_cursor_trail();
        Ok(true)
    }

    /// Replace the window backdrop configuration.
    ///
    /// Changing between opaque and composited rendering recreates the swap
    /// chain; changing only the opacity or tint is free and applies from the
    /// next frame. Configuration code should call this on settings changes,
    /// not every frame.
    ///
    /// If the platform cannot provide acrylic, the renderer keeps (or returns
    /// to) the opaque HWND swap chain and the call still succeeds.
    pub fn set_backdrop(&mut self, options: BackdropOptions) -> Result<()> {
        let options = options.normalized();
        if self.backdrop.is_some() == options.enabled {
            if let Some(backdrop) = self.backdrop.as_mut() {
                backdrop.set_keep_unfocused(options.keep_unfocused);
            }
            self.options = options;
            return Ok(());
        }

        // Drop every reference to the old back buffers before replacing the
        // surface. DirectComposition must also detach the old swap chain before
        // another one is attached to the same HWND.
        self.wait_for_all_frames()?;
        self.back_buffers.clear();
        self.backdrop = None;
        self.swap_chain = None;

        let (swap_chain, backdrop) = create_surface(
            &self.factory,
            &self.queue,
            self.hwnd,
            self.width,
            self.height,
            options,
        )?;

        let (back_buffers, rtv_handles) = create_back_buffers(
            &self.device,
            &swap_chain,
            &self.rtv_heap,
            self.rtv_descriptor_size,
        )?;

        self.swap_chain = Some(swap_chain);
        self.backdrop = backdrop;
        self.back_buffers = back_buffers;
        self.rtv_handles = rtv_handles;
        self.buffer_states = vec![D3D12_RESOURCE_STATE_COMMON; FRAME_COUNT];
        self.options = options;
        Ok(())
    }

    /// Update material properties while keeping the startup window style.
    pub(crate) fn update_backdrop_material(&mut self, mut options: BackdropOptions) {
        options.enabled = self.options.enabled;
        self.options = options.normalized();
        if let Some(backdrop) = &mut self.backdrop {
            backdrop.set_keep_unfocused(self.options.keep_unfocused);
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let changed = (width, height) != (self.width, self.height);
        if width == 0 || height == 0 || (!changed && !self.back_buffers.is_empty()) {
            return Ok(());
        }

        // The swap chain cannot be resized while any references to its back
        // buffers are alive.
        self.wait_for_all_frames()?;
        self.compositor = None;
        self.back_buffers.clear();

        // Composition swap chains resize in place like HWND ones; the
        // DirectComposition visual and the backdrop material stay attached,
        // and the next `Present` + `Commit` shows the new size.
        let swap_chain = self.swap_chain()?.clone();
        if changed {
            unsafe {
                swap_chain.ResizeBuffers(
                    FRAME_COUNT as u32,
                    width,
                    height,
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
            .context("failed to resize the swap chain")?;
            self.width = width;
            self.height = height;
        }

        if std::env::var_os("TEAL_DX12_DEBUG").is_some() {
            let bounds = match unsafe { swap_chain.GetBuffer::<ID3D12Resource>(0) } {
                Ok(buffer) => {
                    let desc = unsafe { buffer.GetDesc() };
                    Some((desc.Width, desc.Height))
                }
                Err(_) => None,
            };
            eprintln!("teal: resize {width}x{height} (back buffer {bounds:?})");
        }

        let (back_buffers, rtv_handles) = create_back_buffers(
            &self.device,
            &swap_chain,
            &self.rtv_heap,
            self.rtv_descriptor_size,
        )?;
        self.back_buffers = back_buffers;
        self.rtv_handles = rtv_handles;
        self.buffer_states = vec![D3D12_RESOURCE_STATE_COMMON; FRAME_COUNT];
        self.text.set_viewport(width, height);
        self.trail.set_viewport(width, height);
        self.built_generation = None;
        self.text.invalidate_geometry();
        Ok(())
    }

    /// Render a frame, always rebuilding the cell geometry.
    pub fn render(&mut self, state: &RenderState) -> Result<()> {
        self.prepare_pane_font_change()?;
        self.built_generation = None;
        let opacity = self.frame_opacity();
        self.present_frame(state, opacity, true)
    }

    /// Render a frame, reusing the cell geometry when `generation` (from
    /// [`crate::session::Session::render_generation`]) matches the last
    /// build. Animation-only frames, such as a moving cursor trail, then cost
    /// a clear and a few draws instead of a full rebuild.
    pub fn render_frame(&mut self, state: &RenderState, generation: u64) -> Result<()> {
        self.prepare_pane_font_change()?;
        let rebuild = self.built_generation != Some(generation);
        let opacity = self.frame_opacity();
        self.present_frame(state, opacity, rebuild)?;
        self.built_generation = Some(generation);
        Ok(())
    }

    /// Render panes and an optional tab bar into one frame.
    ///
    /// Each pane is built and drawn sequentially with a scissor matching its
    /// rectangle. The cursor trail runs only for the focused pane. Per-pane
    /// geometry is cached, so a frame where no pane's generation, rectangle,
    /// or focus changed reuses the previous instances and batches and only
    /// redraws them; when one pane changes, only that pane is rebuilt.
    pub fn render_panes(
        &mut self,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
    ) -> Result<()> {
        self.prepare_pane_font_change()?;
        self.built_generation = None;
        let opacity = self.frame_opacity();
        self.present_panes(panes, tab_bar, clear_rgb, opacity)
    }

    const fn cell_background_opacity(&self, frame_opacity: f32) -> f32 {
        if self.config.background_opacity_cells {
            frame_opacity
        } else {
            1.0
        }
    }

    const fn frame_opacity(&self) -> f32 {
        if self.backdrop.is_some() {
            self.options.opacity
        } else {
            1.0
        }
    }

    fn present_frame(&mut self, state: &RenderState, opacity: f32, rebuild: bool) -> Result<()> {
        let index = unsafe { self.swap_chain()?.GetCurrentBackBufferIndex() } as usize;
        // Only this back buffer's previous frame must be complete before its
        // allocator, list, and instance slot are reused.
        self.wait_for_frame(index)?;
        if self.text.has_retired() {
            self.wait_for_all_frames()?;
        }
        self.prepare_compositor(false, None)?;
        self.text.set_frame(index);
        if self.trail_view.take().is_some() {
            self.reset_cursor_trail();
        }
        let state_before = self.buffer_states[index];
        if std::env::var_os("TEAL_DX12_DEBUG").is_some() {
            eprintln!(
                "teal: render {width}x{height} index {index} opacity {opacity:.2}",
                width = self.width,
                height = self.height
            );
        }

        if rebuild {
            self.glyph_cache.select_size(super::raster_font_px(
                self.config.font_size,
                self.scale_factor,
            ))?;
            self.text.build(
                &mut self.glyph_cache,
                state,
                &self.config.colors,
                opacity,
                self.config.background_opacity_cells,
            )?;
        } else {
            self.text.finish_frame()?;
        }
        if self.text.bg_growth_needed() {
            self.wait_for_all_frames()?;
        }
        self.text.prepare_cell_backgrounds()?;

        let now = Instant::now();
        let (cell_width, cell_height) = self.cell_size();
        let rect = self.surface_rect();
        let placement = self
            .grid_fit(rect, (cell_width, cell_height))
            .place((state.cols, state.rows), 1.0);
        let origin = [placement.clip.x as f32, placement.clip.y as f32];
        self.text.set_scissor(placement.clip);
        self.text.set_draw_transform(origin, 1.0);
        let drawn = self.text.cursor();
        let foreground = state.colors.foreground;
        let trail_frame = TrailFrame {
            surface: [self.width as f32, self.height as f32],
            cell: [cell_width as f32, cell_height as f32],
            cursor: drawn.map(|cursor| offset_cursor(cursor.rect, origin)),
            cursor_color: drawn.map_or([foreground.r, foreground.g, foreground.b], |cursor| {
                cursor.color
            }),
            positioned_by_client: state.cursor.positioned_by_client,
        };
        let trail_quad = self.cursor_trail.update(&trail_frame, now);
        self.last_frame_at = Some(now);

        let allocator = self.frames[index].allocator.clone();
        self.command_list = self.frames[index].list.clone();
        self.command_list_base = self.frames[index].base.clone();
        unsafe {
            allocator
                .Reset()
                .context("failed to reset the command allocator")?;
            self.command_list
                .Reset(&allocator, None::<&ID3D12PipelineState>)
                .context("failed to reset the command list")?;
        }

        let image_draws = ImageDraws::new(
            state,
            self.surface_rect(),
            self.text.scissor(),
            origin,
            1.0,
            [cell_width as f32, cell_height as f32],
            0.0,
        );
        let recorded = self.record(
            index,
            state_before,
            state,
            opacity,
            trail_quad.as_ref(),
            &image_draws,
        );
        let closed =
            unsafe { self.command_list.Close() }.context("failed to close the command list");
        recorded?;
        closed?;

        self.submit_frame(index)
    }

    fn present_panes(
        &mut self,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
        opacity: f32,
    ) -> Result<()> {
        let total_start = Instant::now();
        let index = unsafe { self.swap_chain()?.GetCurrentBackBufferIndex() } as usize;
        let wait_start = Instant::now();
        // Wait for the frame that used this back buffer, not the immediately
        // previous submission, so up to two frames can be in flight.
        self.wait_for_frame(index)?;
        if self.text.has_retired() {
            self.wait_for_all_frames()?;
        }
        let surface = self.surface_rect();
        let needs_isolation = panes.iter().any(|pane| {
            pane.opacity > 0.0
                && pane.is_composited(opacity)
                && !pane.rect.intersection(surface).is_empty()
        });
        let blur_scale = panes
            .iter()
            .filter_map(|pane| {
                let blur = pane.blur(opacity);
                (pane.is_composited(opacity)
                    && blur.enabled()
                    && !pane.rect.intersection(surface).is_empty())
                .then(|| composite::blur_scale(blur.radius()))
            })
            .min();
        self.prepare_compositor(needs_isolation, blur_scale)?;
        self.render_stats.wait_ns += wait_start.elapsed().as_nanos() as u64;
        self.text.set_frame(index);
        let state_before = self.buffer_states[index];
        let now = Instant::now();
        self.last_frame_at = Some(now);

        let allocator = self.frames[index].allocator.clone();
        self.command_list = self.frames[index].list.clone();
        self.command_list_base = self.frames[index].base.clone();
        unsafe {
            allocator
                .Reset()
                .context("failed to reset the command allocator")?;
            self.command_list
                .Reset(&allocator, None::<&ID3D12PipelineState>)
                .context("failed to reset the command list")?;
        }

        let recorded = self.record_panes(
            index,
            state_before,
            panes,
            tab_bar,
            FrameParams {
                clear_rgb,
                opacity,
                now,
            },
        );
        let closed =
            unsafe { self.command_list.Close() }.context("failed to close the command list");
        recorded?;
        closed?;

        let submit_start = Instant::now();
        let submitted = self.submit_frame(index);
        self.render_stats.submit_ns += submit_start.elapsed().as_nanos() as u64;
        self.render_stats.total_ns += total_start.elapsed().as_nanos() as u64;
        submitted
    }

    fn prepare_compositor(&mut self, needs_isolation: bool, blur_scale: Option<u32>) -> Result<()> {
        if !needs_isolation && blur_scale.is_none() {
            return Ok(());
        }
        if needs_isolation && self.composite_pipeline.is_none() {
            self.composite_pipeline = Some(Compositor::create_pipeline(&self.device)?);
        }
        if needs_isolation && self.layer_pipeline.is_none() {
            self.layer_pipeline = Some(Compositor::create_layer_pipeline(&self.device)?);
        }
        if blur_scale.is_some() && self.blur_pipeline.is_none() {
            self.blur_pipeline = Some(Compositor::create_blur_pipeline(&self.device)?);
        }
        if let Some(compositor) = &self.compositor
            && compositor.supports_blur(blur_scale)
        {
            if needs_isolation && !compositor.has_isolated_layer() {
                // Do not rewrite t1 while submitted frames can still read it.
                self.wait_for_all_frames()?;
                self.compositor
                    .as_mut()
                    .expect("compositor exists")
                    .set_isolated_layer(&self.device, needs_isolation)?;
            }
        } else {
            if self.compositor.is_some() {
                self.wait_for_all_frames()?;
            }
            let mut compositor =
                Compositor::new(&self.device, self.width, self.height, blur_scale)?;
            if needs_isolation {
                compositor.set_isolated_layer(&self.device, true)?;
            }
            self.compositor = Some(compositor);
        }
        Ok(())
    }

    fn submit_frame(&mut self, index: usize) -> Result<()> {
        let swap_chain = self.swap_chain()?.clone();
        unsafe {
            self.queue
                .ExecuteCommandLists(&[Some(self.command_list_base.clone())]);
        }
        self.frame_fences.submitted(index);
        self.text.atlas_uploads_submitted();
        self.glyph_cache.finish_atlas_frame();
        self.images.submitted(&self.frames[index].images);
        self.buffer_states[index] = D3D12_RESOURCE_STATE_PRESENT;
        // Never block the UI thread on vsync: a stalled present clumps wheel
        // input into bursts during render floods. Timer pacing and the fence
        // waits bound the presentation queue, so a full queue drops this frame.
        let present = unsafe { swap_chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT) };
        // Even if Present or DirectComposition fails, the command list was
        // submitted and still owns the allocator and upload resources.
        self.signal_pending_frame()?;
        match present {
            present if present.is_ok() => {
                if let Some(backdrop) = &self.backdrop {
                    backdrop.commit()?;
                }
            }
            // Queue full (the DO_NOT_WAIT "would block" case): the frame was
            // not shown, but it did execute, so the buffer is in PRESENT and the
            // fence signalled above still covers its reuse.
            DXGI_ERROR_WAS_STILL_DRAWING => {}
            error => return error.ok().context("failed to present the swap chain"),
        }
        Ok(())
    }

    /// Record one frame into the open command list.
    fn record(
        &mut self,
        index: usize,
        state_before: D3D12_RESOURCE_STATES,
        state: &RenderState,
        opacity: f32,
        trail_quad: Option<&TrailQuad>,
        image_draws: &ImageDraws,
    ) -> Result<()> {
        let frame_images = &mut self.frames[index].images;
        self.images.prepare(
            &self.device,
            &self.command_list,
            frame_images,
            state
                .image_pixels()
                .iter()
                .map(|(&id, pixels)| (id, pixels)),
        )?;
        self.text.upload_atlases(
            &self.command_list,
            &self.glyph_cache,
            &mut self.frames[index].atlas_uploads,
        )?;

        self.transition(
            &self.back_buffers[index],
            state_before,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );

        // Acrylic uses a premultiplied composition surface: the clear color is
        // `tint * opacity` with alpha `opacity`. The text pipeline blends
        // straight-alpha glyphs with ONE/INV_SRC_ALPHA for alpha, which keeps
        // the premultiplied invariant. With no backdrop this reduces to the
        // original opaque clear.
        let background = state.colors.background;
        let tint = self
            .options
            .tint
            .unwrap_or([background.r, background.g, background.b]);
        let clear = [
            f32::from(tint[0]) / 255.0 * opacity,
            f32::from(tint[1]) / 255.0 * opacity,
            f32::from(tint[2]) / 255.0 * opacity,
            opacity,
        ];

        let rtv = self.rtv_handles[index];
        unsafe {
            self.command_list.OMSetRenderTargets(
                1,
                Some(&rtv as *const D3D12_CPU_DESCRIPTOR_HANDLE),
                false,
                None,
            );
            self.command_list.ClearRenderTargetView(rtv, &clear, None);
        }

        let draw_images = |layer| {
            self.images.draw(
                &self.command_list,
                &self.frames[index].images,
                image_draws,
                layer,
            );
        };
        draw_images(ImageLayer::BelowBackground);
        // The trail goes over cell backgrounds and under glyphs
        // and the live cursor (its shader masks the cursor rectangle).
        if self.text.pane_draw_count() > 0 {
            let draw = self.text.pane_draw(0).clone();
            let cell_opacity = self.cell_background_opacity(opacity);
            self.text.draw_cell_backgrounds(
                &self.command_list,
                &draw,
                cell_opacity,
                padding_extension(
                    self.config.padding_color,
                    state,
                    self.surface_rect(),
                    self.text.scissor(),
                    0,
                    draw.cell_size[1] as u32,
                ),
            )?;
        }
        draw_images(ImageLayer::BelowText);
        self.text.draw_background(&self.command_list);
        if let Some(quad) = trail_quad {
            self.trail
                .draw(&self.command_list, quad, Some(self.text.scissor()))?;
        }
        self.text.draw_foreground(&self.command_list);
        draw_images(ImageLayer::AboveText);

        self.transition(
            &self.back_buffers[index],
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        );

        Ok(())
    }

    fn record_panes(
        &mut self,
        index: usize,
        state_before: D3D12_RESOURCE_STATES,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        params: FrameParams,
    ) -> Result<()> {
        let FrameParams {
            clear_rgb,
            opacity,
            now,
        } = params;
        self.transition(
            &self.back_buffers[index],
            state_before,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );

        let tint = self
            .config
            .divider_color
            .or(self.options.tint)
            .unwrap_or(clear_rgb);
        let clear = [
            f32::from(tint[0]) / 255.0 * opacity,
            f32::from(tint[1]) / 255.0 * opacity,
            f32::from(tint[2]) / 255.0 * opacity,
            opacity,
        ];
        let rtv = self.rtv_handles[index];
        unsafe {
            self.command_list.OMSetRenderTargets(
                1,
                Some(&rtv as *const D3D12_CPU_DESCRIPTOR_HANDLE),
                false,
                None,
            );
            self.command_list.ClearRenderTargetView(rtv, &clear, None);
        }

        if let Some(bar) = tab_bar {
            self.clear_rect(rtv, bar.rect, bar.inactive, opacity);
            if let Some(active) = bar.tabs.get(bar.active) {
                self.clear_rect(rtv, *active, bar.active_color, opacity);
            }
        }

        if std::env::var_os("TEAL_DX12_DEBUG").is_some() {
            for pane in panes {
                eprintln!(
                    "teal: pane {}x{} at {},{} focused={}",
                    pane.rect.width, pane.rect.height, pane.rect.x, pane.rect.y, pane.focused
                );
            }
        }

        // Build every pane into one instance buffer. D3D12 executes draws after
        // recording, so rebuilding/uploading per pane would make every draw
        // read the last pane's instances. Unchanged panes are copied from the
        // per-pane cache instead of walking every cell again.
        let build_start = Instant::now();
        let mut build = self.text.build_frame(
            &mut self.glyph_cache,
            panes,
            &self.config.colors,
            self.config.font_size,
            self.scale_factor,
            opacity,
            self.config.background_opacity_cells,
        )?;
        let surface = self.surface_rect();
        self.glyph_cache.select_size(super::raster_font_px(
            self.config.font_size,
            self.scale_factor,
        ))?;
        let upload_start = Instant::now();
        let instances_uploaded = self.text.finish_frame()?;
        build.upload_ns = upload_start.elapsed().as_nanos() as u64;
        self.render_stats.build_ns += build_start.elapsed().as_nanos() as u64;
        if self.text.bg_growth_needed() {
            // Replacing the shared bitmap texture or its SRV while an earlier
            // frame samples it would change that frame's bindings.
            self.wait_for_all_frames()?;
        }
        let bg_start = Instant::now();
        self.text.prepare_cell_backgrounds()?;
        self.render_stats.bg_ns += bg_start.elapsed().as_nanos() as u64;

        let frame_images = &mut self.frames[index].images;
        self.images.prepare(
            &self.device,
            &self.command_list,
            frame_images,
            panes
                .iter()
                .filter(|pane| !pane.rect.intersection(surface).is_empty())
                .flat_map(PaneFrame::image_sources),
        )?;
        self.text.upload_atlases(
            &self.command_list,
            &self.glyph_cache,
            &mut self.frames[index].atlas_uploads,
        )?;

        self.record_render_stats(now, &build, instances_uploaded);

        let pane_count = panes.iter().filter(|pane| pane.viewer.is_none()).count();
        let trail_pane = panes
            .iter()
            .find(|pane| pane.focused && !pane.moving && pane.font_origin.is_none());
        let trail_view = trail_pane.map(|pane| TrailView {
            pane_id: pane.id,
            rect: pane.rect,
            viewport_generation: pane.viewport_generation,
        });
        let hop = self.cursor_trail.options().enabled()
            && self.cursor_trail.options().terminal_hopping
            && self
                .trail_view
                .zip(trail_view)
                .is_some_and(|(from, to)| from.pane_id != to.pane_id);
        if hop {
            self.cursor_trail.set_reduced_motion(os_reduced_motion());
            self.hopping_trail = self.cursor_trail.is_enabled();
        } else if trail_view != self.trail_view {
            self.reset_cursor_trail();
        }
        self.trail_view = trail_view;
        let draw_start = Instant::now();
        let back_buffer = &self.back_buffers[index];
        let frame_images = &self.frames[index].images;
        enum Draw {
            Pane(usize),
            HoppingTrail,
        }
        let mut layers: Vec<_> = panes
            .iter()
            .enumerate()
            .map(|(index, pane)| (pane.z_index, Draw::Pane(index)))
            // Draw the trail across all terminal panes.
            .chain(self.hopping_trail.then(|| {
                let z = panes.iter().map(|pane| pane.z_index).max().unwrap_or(0);
                (z, Draw::HoppingTrail)
            }))
            .collect();
        layers.sort_by_key(|(z, _)| *z);

        let mut hopping_quad = None;
        for (_, layer) in layers {
            let index = match layer {
                Draw::Pane(index) => index,
                Draw::HoppingTrail => {
                    if let Some(quad) = &hopping_quad {
                        self.trail.draw(&self.command_list, quad, None)?;
                    }
                    continue;
                }
            };
            let pane = &panes[index];
            if pane.opacity <= 0.0
                || pane.rect.width == 0
                || pane.rect.height == 0
                || pane.rect.x >= self.width
                || pane.rect.y >= self.height
            {
                continue;
            }
            let bg = pane.state.colors.background;
            let pane_bg = [bg.r, bg.g, bg.b];
            let pane_tint = if pane.viewer.is_some() {
                [10, 12, 16]
            } else {
                self.options.tint.unwrap_or(pane_bg)
            };
            let pane_opacity = pane.background_opacity(opacity);
            let isolated = self
                .compositor
                .as_ref()
                .filter(|_| pane.is_composited(opacity));
            if let Some(compositor) = isolated {
                compositor.begin_layer(
                    &self.command_list,
                    pane.rect,
                    premultiplied(pane_tint, pane_opacity),
                );
            } else if pane.floating || pane.moving || pane_tint != tint {
                self.clear_rect(rtv, pane.rect, pane_tint, pane_opacity);
            }
            let draw = self.text.pane_draw(index).clone();
            let cell = (draw.cell_size[0] as u32, draw.cell_size[1] as u32);
            let placement = self
                .grid_fit(
                    SurfaceRect {
                        width: pane.layout_size[0],
                        height: pane.layout_size[1],
                        ..pane.rect
                    },
                    cell,
                )
                .with_shared(pane.shared)
                .place((pane.state.cols, pane.state.rows), pane.font_scale);
            let mut clip = placement.clip;
            let grid_origin = if let Some(viewer) = pane.viewer {
                clip = surface;
                viewer.label_origin(cell)
            } else if let Some([x, y]) = pane.font_origin {
                let x = pane.rect.x as f32 + x;
                let y = pane.rect.y as f32 + y;
                clip.width = clip
                    .x
                    .saturating_add(clip.width)
                    .saturating_sub(x.floor() as u32);
                clip.height = clip
                    .y
                    .saturating_add(clip.height)
                    .saturating_sub(y.floor() as u32);
                clip.x = x.floor() as u32;
                clip.y = y.floor() as u32;
                [x, y]
            } else {
                [clip.x as f32, clip.y as f32]
            };
            if pane.state.overscan.below != 0 {
                let grid_height =
                    (f32::from(pane.state.rows) * draw.cell_size[1] * pane.font_scale).ceil();
                clip.height = clip.height.min(grid_height as u32);
            }
            let scroll_offset = pane.scroll_offset as f32 * pane.font_scale;
            let origin = [grid_origin[0], grid_origin[1] - scroll_offset];
            self.text.set_scissor(clip.intersection(pane.rect));
            self.text.set_draw_transform(origin, pane.font_scale);
            let focused_trail = if pane.focused
                && !pane.moving
                && pane.font_origin.is_none()
                && pane.scroll_offset == 0
                && self.cursor_trail.is_enabled()
            {
                let foreground = pane.state.colors.foreground;
                let trail_frame = TrailFrame {
                    surface: [self.width as f32, self.height as f32],
                    cell: draw.cell_size,
                    cursor: draw.cursor.map(|cursor| offset_cursor(cursor.rect, origin)),
                    cursor_color: draw
                        .cursor
                        .map_or([foreground.r, foreground.g, foreground.b], |cursor| {
                            cursor.color
                        }),
                    positioned_by_client: pane.state.cursor.positioned_by_client,
                };
                let quad = if hop {
                    self.cursor_trail.retarget_terminal(&trail_frame, now)
                } else {
                    self.cursor_trail.update(&trail_frame, now)
                };
                if self.hopping_trail {
                    hopping_quad = quad;
                    self.hopping_trail = self.cursor_trail.next_wakeup(now).is_some();
                    None
                } else {
                    quad
                }
            } else {
                None
            };

            let image_draws = if let Some(viewer) = pane.viewer {
                ImageDraws::viewer(viewer, surface)
            } else {
                ImageDraws::new(
                    pane.state,
                    surface,
                    self.text.scissor(),
                    grid_origin,
                    pane.font_scale,
                    draw.cell_size,
                    scroll_offset,
                )
            };
            let draw_images = |layer| {
                self.images
                    .draw(&self.command_list, frame_images, &image_draws, layer);
            };
            draw_images(ImageLayer::BelowBackground);
            let cell_opacity = self.cell_background_opacity(pane_opacity);
            let extend = padding_extension(
                self.config.padding_color,
                pane.state,
                pane.rect,
                self.text.scissor(),
                pane.scroll_offset,
                cell.1,
            );
            self.text
                .draw_cell_backgrounds(&self.command_list, &draw, cell_opacity, extend)?;
            draw_images(ImageLayer::BelowText);
            self.text
                .draw_background_range(&self.command_list, &draw.batch_range);
            if let Some(quad) = focused_trail.as_ref() {
                // The trail pipeline owns its pipeline state, so it needs the
                // pane clip explicitly rather than the text scissor set above.
                let scissor = self.text.scissor();
                self.trail.draw(&self.command_list, quad, Some(scissor))?;
            }
            self.text
                .draw_foreground_range(&self.command_list, &draw.batch_range);
            draw_images(ImageLayer::AboveText);
            let dim = self.config.splits.overlay(
                pane.focused || pane.viewer.is_some(),
                pane_count,
                pane_bg,
            );
            if let Some(compositor) = isolated {
                let dim = dim.map_or([0.0; 4], |[r, g, b, alpha]| {
                    premultiplied([r, g, b], f32::from(alpha) / 255.0)
                });
                let blur = pane.blur(opacity);
                let pipeline = if blur.enabled() || pane.replaces_clear() {
                    &self.composite_pipeline
                } else {
                    &self.layer_pipeline
                };
                compositor.draw(
                    pipeline.as_ref().expect("pane compositor pipeline exists"),
                    self.blur_pipeline.as_ref(),
                    &self.command_list,
                    back_buffer,
                    rtv,
                    CompositeEffect {
                        mask: RoundedMask {
                            radii: [pane.corner_radius; 4],
                            ..RoundedMask::rectangle(pane.rect)
                        },
                        blur,
                        layer_dim: Some(dim),
                        layer_opacity: pane.opacity,
                        clear: pane.replaces_clear().then_some(clear),
                        border: pane.border,
                        border_widths: pane.border_widths(),
                    },
                );
            } else if let Some(color) = dim {
                self.text.set_scissor(pane.rect);
                self.text.draw_pane_overlay(&self.command_list, color);
            }
        }

        // Restore full-surface scissor for any later draws.
        self.text.set_scissor(self.surface_rect());
        self.text.set_draw_transform([0.0; 2], 1.0);

        self.transition(
            &self.back_buffers[index],
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        );

        self.render_stats.draw_ns += draw_start.elapsed().as_nanos() as u64;
        Ok(())
    }

    /// Accumulate `TEAL_RENDER_DEBUG` counters and print a periodic summary.
    fn record_render_stats(&mut self, now: Instant, build: &FrameBuild, instances_uploaded: bool) {
        self.render_stats.frames += 1;
        if build.panes_rebuilt > 0 {
            self.render_stats.rebuilt_frames += 1;
        }
        self.render_stats.panes_rebuilt += build.panes_rebuilt as u64;
        self.render_stats.rows_rebuilt += build.rows_rebuilt as u64;
        self.render_stats.geom_ns += build.geometry_ns;
        self.render_stats.assemble_ns += build.assemble_ns;
        self.render_stats.upload_ns += build.upload_ns;
        if instances_uploaded {
            self.render_stats.instances_uploaded += self.text.instance_count() as u64;
            self.render_stats.bytes_uploaded += self.text.instance_bytes() as u64;
        }

        if !self.render_debug {
            return;
        }
        let since = *self.render_stats_at.get_or_insert(now);
        if now.saturating_duration_since(since) < RENDER_STATS_INTERVAL {
            return;
        }
        let frames = self.render_stats.frames as f64;
        let ms = |ns: u64| ns as f64 / frames / 1.0e6;
        eprintln!(
            "teal: render stats: {} frames, {} rebuilt, {} panes rebuilt, \
             {} rows rebuilt, {} instances uploaded ({:.1} KiB); \
             wait {:.2} ms, build {:.2} ms (geom {:.2}, assemble {:.2}, \
             upload {:.2}), bg {:.2} ms, draw {:.2} ms, submit {:.2} ms, \
              total {:.2} ms, drain {:.2} ms, snapshot {:.2} ms",
            self.render_stats.frames,
            self.render_stats.rebuilt_frames,
            self.render_stats.panes_rebuilt,
            self.render_stats.rows_rebuilt,
            self.render_stats.instances_uploaded,
            self.render_stats.bytes_uploaded as f64 / 1024.0,
            ms(self.render_stats.wait_ns),
            ms(self.render_stats.build_ns),
            ms(self.render_stats.geom_ns),
            ms(self.render_stats.assemble_ns),
            ms(self.render_stats.upload_ns),
            ms(self.render_stats.bg_ns),
            ms(self.render_stats.draw_ns),
            ms(self.render_stats.submit_ns),
            ms(self.render_stats.total_ns),
            ms(self.render_stats.drain_ns),
            ms(self.render_stats.snapshot_ns),
        );
        self.render_stats = RenderStats::default();
        self.render_stats_at = Some(now);
    }

    fn clear_rect(
        &self,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        rect: SurfaceRect,
        rgb: [u8; 3],
        opacity: f32,
    ) {
        let color = premultiplied(rgb, opacity);
        let area = RECT {
            left: rect.x as i32,
            top: rect.y as i32,
            right: rect.x.saturating_add(rect.width.max(1)) as i32,
            bottom: rect.y.saturating_add(rect.height.max(1)) as i32,
        };
        unsafe {
            self.command_list
                .ClearRenderTargetView(rtv, &color, Some(&[area]));
        }
    }

    fn surface_rect(&self) -> SurfaceRect {
        SurfaceRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    fn swap_chain(&self) -> Result<&IDXGISwapChain3> {
        self.swap_chain
            .as_ref()
            .context("the swap chain is not initialized")
    }

    fn transition(
        &self,
        resource: &ID3D12Resource,
        state_before: D3D12_RESOURCE_STATES,
        state_after: D3D12_RESOURCE_STATES,
    ) {
        transition_resource(&self.command_list, resource, state_before, state_after);
    }
}

fn premultiplied(rgb: [u8; 3], opacity: f32) -> [f32; 4] {
    let [r, g, b] = rgb.map(|channel| f32::from(channel) / 255.0 * opacity);
    [r, g, b, opacity]
}

fn offset_cursor([left, top, right, bottom]: [f32; 4], [x, y]: [f32; 2]) -> [f32; 4] {
    [left + x, top + y, right + x, bottom + y]
}

fn padding_extension(
    mode: crate::config::window::PaddingColor,
    state: &RenderState,
    rect: SurfaceRect,
    grid_clip: RECT,
    scroll_offset: u32,
    cell_height: u32,
) -> Option<BackgroundPadding> {
    if grid_clip.left >= grid_clip.right || grid_clip.top >= grid_clip.bottom {
        return None;
    }
    let [extend_top, extend_bottom] =
        super::padding::extended_rows_at_offset(mode, state, scroll_offset, cell_height)?;
    Some(BackgroundPadding {
        rect,
        extend_top,
        extend_bottom,
        viewport_rows: state.rows,
        scroll_offset,
    })
}

fn transition_resource(
    list: &ID3D12GraphicsCommandList,
    resource: &ID3D12Resource,
    state_before: D3D12_RESOURCE_STATES,
    state_after: D3D12_RESOURCE_STATES,
) {
    let transition = D3D12_RESOURCE_TRANSITION_BARRIER {
        pResource: ManuallyDrop::new(Some(resource.clone())),
        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
        StateBefore: state_before,
        StateAfter: state_after,
    };
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(transition),
        },
    };

    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&barrier));
        // The GPU does not retain the resource reference, so release the
        // temporary COM reference that the barrier description held.
        ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
    }
}

impl Renderer {
    /// Block until every in-flight frame has completed.
    ///
    /// Used before swap-chain resize/recreation, atlas invalidation, and on
    /// drop, where shared resources must not be replaced under a frame.
    fn wait_for_all_frames(&mut self) -> Result<()> {
        self.signal_pending_frame()?;
        self.wait_fence(self.frame_fences.queued)?;
        for frame in &mut self.frames {
            frame.atlas_uploads.clear();
            frame.images.release_resources();
        }
        self.text.clear_retired();
        Ok(())
    }

    /// Wait for the frame that used `index` before reusing its allocator,
    /// command list, and instance slot.
    fn wait_for_frame(&mut self, index: usize) -> Result<()> {
        self.signal_pending_frame()?;
        self.wait_fence(self.frame_fences.slots[index])?;
        self.frames[index].atlas_uploads.clear();
        self.frames[index].images.release_resources();
        Ok(())
    }

    /// Signal after submission, or retry on the same queue before reusing
    /// frame resources. A later successful signal still covers that work.
    fn signal_pending_frame(&mut self) -> Result<()> {
        self.frame_fences.signal_pending(|value| {
            unsafe { self.queue.Signal(&self.fence, value) }
                .context("failed to signal the frame fence")
        })
    }

    fn wait_fence(&mut self, value: u64) -> Result<()> {
        if value == 0 {
            return Ok(());
        }
        loop {
            let completed = unsafe { self.fence.GetCompletedValue() };
            if completed == u64::MAX {
                unsafe { self.device.GetDeviceRemovedReason() }
                    .context("Direct3D 12 device was removed")?;
                bail!("Direct3D 12 fence reported a removed device");
            }
            if completed >= value {
                return Ok(());
            }
            unsafe {
                self.fence
                    .SetEventOnCompletion(value, self.fence_event)
                    .context("failed to register the frame fence event")?;
                if WaitForSingleObject(self.fence_event, INFINITE) != WAIT_OBJECT_0 {
                    return Err(windows::core::Error::from_thread())
                        .context("failed to wait for the Direct3D 12 queue");
                }
            }
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // On a live device a fence error does not make a submission safe
        // to release. Retry instead of freeing resources still in GPU use.
        if let Err(err) = self.wait_for_all_frames()
            && unsafe { self.device.GetDeviceRemovedReason() }.is_ok()
        {
            eprintln!("teal: waiting to release Direct3D 12 resources: {err:#}");
            loop {
                std::thread::sleep(Duration::from_millis(50));
                if self.wait_for_all_frames().is_ok()
                    || unsafe { self.device.GetDeviceRemovedReason() }.is_err()
                {
                    break;
                }
            }
        }
        unsafe {
            let _ = CloseHandle(self.fence_event);
        }
    }
}

/// Create the swap chain and, when requested, the acrylic backdrop for it.
///
/// The composited path keeps its composition swap chain even when the blur API
/// is unavailable: the host creates the window without a redirection bitmap in
/// that mode, so an HWND swap chain is not a viable fallback. Only a failure to
/// create the composition swap chain itself falls back to the opaque path.
fn create_surface(
    factory: &IDXGIFactory4,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    width: u32,
    height: u32,
    options: BackdropOptions,
) -> Result<(IDXGISwapChain3, Option<Backdrop>)> {
    if options.enabled {
        match create_composition_swap_chain(factory, queue, width, height) {
            Ok(swap_chain) => match Backdrop::attach(hwnd, &swap_chain, options.keep_unfocused) {
                Ok(backdrop) => {
                    let tint = match options.tint {
                        Some([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
                        None => "terminal background".to_owned(),
                    };
                    eprintln!(
                        "teal: backdrop enabled: {} (opacity {:.2}, tint {tint})",
                        backdrop.kind().name(),
                        options.opacity
                    );
                    return Ok((swap_chain, Some(backdrop)));
                }
                Err(err) => {
                    // The window has no redirection surface in this mode, so
                    // keep the composition swap chain and render an opaque
                    // background through it. `frame_opacity` is 1.0 without a
                    // backdrop, and the clear color is premultiplied.
                    eprintln!(
                        "teal: acrylic backdrop unavailable; continuing with an \
                         opaque composition surface: {err:#}"
                    );
                    return Ok((swap_chain, None));
                }
            },
            Err(err) => {
                eprintln!(
                    "teal: composition swap chain unavailable ({err:#}); \
                     falling back to an opaque window. Restart without \
                     TEAL_ACRYLIC to use a normally redirected window."
                );
            }
        }
    }

    let swap_chain = create_hwnd_swap_chain(factory, queue, hwnd, width, height)?;
    Ok((swap_chain, None))
}

/// Opaque swap chain used when acrylic is disabled or unavailable.
///
/// DWM ignores the alpha channel of HWND swap chains, so this path keeps the
/// original `DXGI_ALPHA_MODE_IGNORE` / `FLIP_DISCARD` configuration.
fn create_hwnd_swap_chain(
    factory: &IDXGIFactory4,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain3> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: FRAME_COUNT as u32,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };

    unsafe { factory.CreateSwapChainForHwnd(queue, hwnd, &desc, None, None::<&IDXGIOutput>) }
        .context("failed to create the DXGI swap chain")?
        .cast()
        .context("the swap chain does not support IDXGISwapChain3")
}

/// Premultiplied composition swap chain attached to the window through
/// DirectComposition. DWM composites it with per-pixel alpha, which HWND swap
/// chains do not support.
fn create_composition_swap_chain(
    factory: &IDXGIFactory4,
    queue: &ID3D12CommandQueue,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain3> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: FRAME_COUNT as u32,
        // Composition surfaces are presented 1:1; the renderer resizes them
        // with the window instead of letting DWM scale stale buffers.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };

    unsafe { factory.CreateSwapChainForComposition(queue, &desc, None::<&IDXGIOutput>) }
        .context("failed to create the composition swap chain")?
        .cast()
        .context("the composition swap chain does not support IDXGISwapChain3")
}

fn create_back_buffers(
    device: &ID3D12Device,
    swap_chain: &IDXGISwapChain3,
    rtv_heap: &ID3D12DescriptorHeap,
    descriptor_size: u32,
) -> Result<(Vec<ID3D12Resource>, Vec<D3D12_CPU_DESCRIPTOR_HANDLE>)> {
    let rtv_start = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
    let mut buffers = Vec::with_capacity(FRAME_COUNT);
    let mut handles = Vec::with_capacity(FRAME_COUNT);

    for index in 0..FRAME_COUNT {
        let buffer: ID3D12Resource = unsafe { swap_chain.GetBuffer(index as u32) }
            .with_context(|| format!("failed to acquire swap chain buffer {index}"))?;
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: rtv_start.ptr + index * descriptor_size as usize,
        };
        unsafe { device.CreateRenderTargetView(&buffer, None, handle) };
        buffers.push(buffer);
        handles.push(handle);
    }

    Ok((buffers, handles))
}

/// Whether Windows asks apps to reduce motion ("Show animations in Windows"
/// is off), the platform equivalent of `prefers-reduced-motion`.
pub fn os_reduced_motion() -> bool {
    let mut animations = BOOL(1);
    let queried = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut animations as *mut BOOL as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    queried.is_ok() && !animations.as_bool()
}

/// A software device for renderer tests, when the DX12 runtime is available.
#[cfg(test)]
fn warp_device() -> Option<ID3D12Device> {
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

    let factory: IDXGIFactory4 =
        unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }.ok()?;
    let adapter: IDXGIAdapter = unsafe { factory.EnumWarpAdapter() }.ok()?;
    let mut device = None;
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }.ok()?;
    device
}

fn enable_debug_layer(enabled: bool) {
    if !enabled {
        return;
    }

    let mut debug: Option<ID3D12Debug> = None;
    if unsafe { D3D12GetDebugInterface(&mut debug) }.is_ok()
        && let Some(debug) = debug
    {
        unsafe { debug.EnableDebugLayer() };
    }
}

fn win32_hwnd(window: &Window) -> Result<HWND> {
    let handle = window
        .window_handle()
        .context("the window has no raw platform handle")?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Ok(HWND(handle.hwnd.get() as *mut c_void)),
        _ => bail!("expected a Win32 window handle"),
    }
}
