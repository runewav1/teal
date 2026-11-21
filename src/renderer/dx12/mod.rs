//! Direct3D 12 renderer backend.
//!
//! This is the M0 bring-up path: a DXGI flip-model swap chain attached to the
//! `winit` window, cleared to a solid color every frame. Terminal glyph and
//! cell rendering is layered on top of this command list in later milestones.
//!
//! Architecture note: the backend mirrors the shape of Windows Terminal's
//! `BackendD3D` rather than its D2D layer. The queue, swap chain, descriptor
//! heaps, and frame fence are the pieces that survive unchanged once glyph
//! atlases and instanced cell quads are added.

mod acrylic;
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
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGIOutput, IDXGISwapChain3,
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
use crate::renderer::{
    BackdropOptions, Insets, PaneFrame, RendererConfig, SurfaceRect, TabBarFrame,
};
use crate::terminal::render::RenderState;

use self::acrylic::Backdrop;
use self::text::TextPipeline;
use self::trail::TrailPipeline;

const FRAME_COUNT: usize = 2;
/// Animation frame interval until the host reports the display refresh rate.
const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// Per-frame values shared by every pane in a frame.
#[derive(Clone, Copy)]
struct FrameParams {
    clear_rgb: [u8; 3],
    opacity: f32,
    now: Instant,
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
    command_allocator: ID3D12CommandAllocator,
    command_list: ID3D12GraphicsCommandList,
    command_list_base: ID3D12CommandList,
    fence: ID3D12Fence,
    fence_value: u64,
    fence_event: HANDLE,
    text: TextPipeline,
    glyph_cache: GlyphCache,
    cursor_trail: CursorTrail,
    trail: TrailPipeline,
    /// Render generation the text instances were last built from; `None`
    /// forces a rebuild.
    built_generation: Option<u64>,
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
    pub fn new(window: &Window) -> Result<Self> {
        Self::new_with(window, BackdropOptions::from_env())
    }

    /// Create the renderer with explicit backdrop options.
    ///
    /// The host builds these from [`crate::config::Config`] via
    /// [`BackdropOptions::from_config`]. The window must already have been
    /// created with `WS_EX_NOREDIRECTIONBITMAP` when the backdrop is enabled.
    pub fn new_with(window: &Window, options: BackdropOptions) -> Result<Self> {
        Self::new_inner(window, options, RendererConfig::default())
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
        Self::new_inner(window, options, config)
    }

    fn new_inner(
        window: &Window,
        options: BackdropOptions,
        config: RendererConfig,
    ) -> Result<Self> {
        let debug = std::env::var_os("MINA_DX12_DEBUG").is_some();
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
                "mina: initial surface {width}x{height} (scale factor {})",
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

        let command_allocator: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
                .context("failed to create the command allocator")?;
        let command_list: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &command_allocator,
                None::<&ID3D12PipelineState>,
            )
        }
        .context("failed to create the command list")?;
        unsafe { command_list.Close() }.context("failed to close the command list")?;
        let command_list_base: ID3D12CommandList = command_list
            .cast()
            .context("failed to obtain the base command list interface")?;

        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .context("failed to create the frame fence")?;
        let fence_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("failed to create the frame fence event")?;

        let scale_factor = window.scale_factor() as f32;
        let font_px = config.font_size.max(1.0) * scale_factor;
        let font_stack = FontStack::load(config.font_family.as_deref(), font_px)
            .context("failed to load a terminal font")?;
        let glyph_cache = GlyphCache::new(font_stack);
        let padding = config.padding.scaled(scale_factor);
        let mut text = TextPipeline::new(&device)?;
        text.set_viewport(width, height);
        let mut trail = TrailPipeline::new(&device);
        trail.set_viewport(width, height);
        let mut cursor_trail = CursorTrail::new(CursorTrailOptions::from_env());
        cursor_trail.set_reduced_motion(os_reduced_motion());

        Ok(Self {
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
            command_allocator,
            command_list,
            command_list_base,
            fence,
            fence_value: 0,
            fence_event,
            text,
            glyph_cache,
            cursor_trail,
            trail,
            built_generation: None,
            last_frame_at: None,
            frame_interval: DEFAULT_FRAME_INTERVAL,
            config,
            padding,
            scale_factor,
            width,
            height,
        })
    }

    /// Replace the cursor trail configuration. Takes effect on the next
    /// frame; in-flight motion continues unless the trail is disabled.
    ///
    /// The trail also stays off while Windows' "Show animations in Windows"
    /// setting is off, which is re-read here.
    pub fn set_cursor_trail(&mut self, options: CursorTrailOptions) {
        self.cursor_trail.set_options(options);
        self.cursor_trail.set_reduced_motion(os_reduced_motion());
    }

    /// The current cursor trail configuration.
    pub fn cursor_trail(&self) -> &CursorTrailOptions {
        self.cursor_trail.options()
    }

    /// Drop any in-flight cursor trail, for example after a viewport scroll
    /// so the trail does not animate across the scroll.
    pub fn reset_cursor_trail(&mut self) {
        self.cursor_trail.reset();
    }

    /// Set the animation frame interval, normally from the display refresh
    /// rate.
    pub fn set_frame_interval(&mut self, interval: Duration) {
        if !interval.is_zero() {
            self.frame_interval = interval;
        }
    }

    /// When the host should redraw for an animation, if anything animates.
    pub fn next_frame_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        match self.cursor_trail.next_wakeup(now)? {
            Wakeup::Frame => Some(
                self.last_frame_at
                    .map_or(now, |last| (last + self.frame_interval).max(now)),
            ),
            Wakeup::At(at) => Some(at),
        }
    }

    /// Cell dimensions in physical pixels.
    pub fn cell_size(&self) -> (u32, u32) {
        let metrics = self.glyph_cache.metrics();
        (metrics.cell_width.max(1), metrics.cell_height.max(1))
    }

    /// Padding between the surface edge and the grid, in whole physical
    /// pixels so glyphs stay pixel-aligned.
    pub fn padding_insets(&self) -> Insets {
        self.padding
    }

    /// Legacy uniform padding accessor.
    ///
    /// New callers should use [`Self::padding_insets`] so asymmetric
    /// `window-padding-x`/`window-padding-y` values are honored.
    pub fn padding(&self) -> u32 {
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
        let (cell_width, cell_height) = self.cell_size();
        let usable_width =
            (rect.width as f32 - (self.padding.left + self.padding.right) as f32).max(1.0);
        let usable_height =
            (rect.height as f32 - (self.padding.top + self.padding.bottom) as f32).max(1.0);
        let cols = (usable_width / cell_width as f32).floor() as u32;
        let rows = (usable_height / cell_height as f32).floor() as u32;
        (
            cols.clamp(1, u32::from(u16::MAX)) as u16,
            rows.clamp(1, u32::from(u16::MAX)) as u16,
        )
    }

    /// The configured font size in points.
    pub fn font_size(&self) -> f32 {
        self.config.font_size
    }

    /// Change the font size in points and reset the glyph cache.
    ///
    /// The caller should read [`Self::cell_size`] afterwards, forward the new
    /// cell geometry to the terminal session, and recompute the grid.
    pub fn set_font_size(&mut self, size: f32) -> Result<()> {
        let size = if size.is_finite() {
            size.clamp(1.0, 255.0)
        } else {
            self.config.font_size
        };
        let px = size * self.scale_factor;
        self.glyph_cache
            .set_size(px)
            .context("failed to change the font size")?;
        self.config.font_size = size;
        self.built_generation = None;
        Ok(())
    }

    /// Apply a new text and layout configuration.
    ///
    /// A font family or size change reloads the font stack and drops the old
    /// atlas. Padding changes only affect the grid and draw origin, so they
    /// apply on the next frame.
    pub fn apply_config(&mut self, config: RendererConfig) -> Result<()> {
        let font_px = config.font_size.max(1.0) * self.scale_factor;
        let family_changed = config.font_family != self.config.font_family;
        let size_changed =
            (font_px - self.config.font_size.max(1.0) * self.scale_factor).abs() > f32::EPSILON;
        if family_changed || size_changed {
            let stack = FontStack::load(config.font_family.as_deref(), font_px)
                .context("failed to reload the terminal font")?;
            self.glyph_cache = GlyphCache::new(stack);
        }
        self.padding = config.padding.scaled(self.scale_factor);
        self.config = config;
        self.built_generation = None;
        Ok(())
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
            self.options = options;
            return Ok(());
        }

        // Drop every reference to the old back buffers before replacing the
        // surface. DirectComposition must also detach the old swap chain before
        // another one is attached to the same HWND.
        self.wait_for_gpu()?;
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

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width == self.width && height == self.height) {
            return Ok(());
        }

        // The swap chain cannot be resized while any references to its back
        // buffers are alive.
        self.wait_for_gpu()?;
        self.back_buffers.clear();

        // Composition swap chains resize in place like HWND ones; the
        // DirectComposition visual and the backdrop material stay attached,
        // and the next `Present` + `Commit` shows the new size.
        let swap_chain = self.swap_chain()?.clone();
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

        if std::env::var_os("MINA_DX12_DEBUG").is_some() {
            let bounds = match unsafe { swap_chain.GetBuffer::<ID3D12Resource>(0) } {
                Ok(buffer) => {
                    let desc = unsafe { buffer.GetDesc() };
                    Some((desc.Width, desc.Height))
                }
                Err(_) => None,
            };
            eprintln!("mina: resize {width}x{height} (back buffer {bounds:?})");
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
        self.width = width;
        self.height = height;
        self.text.set_viewport(width, height);
        self.trail.set_viewport(width, height);
        self.built_generation = None;
        Ok(())
    }

    /// Render a frame, always rebuilding the cell geometry.
    pub fn render(&mut self, state: &RenderState) -> Result<()> {
        self.built_generation = None;
        let opacity = self.frame_opacity();
        self.present_frame(state, opacity, true)
    }

    /// Render a frame, reusing the cell geometry when `generation` (from
    /// [`crate::session::Session::render_generation`]) matches the last
    /// build. Animation-only frames, such as a moving cursor trail, then cost
    /// a clear and a few draws instead of a full rebuild.
    pub fn render_frame(&mut self, state: &RenderState, generation: u64) -> Result<()> {
        let rebuild = self.built_generation != Some(generation);
        let opacity = self.frame_opacity();
        self.present_frame(state, opacity, rebuild)?;
        self.built_generation = Some(generation);
        Ok(())
    }

    /// Render multiple panes (and an optional tab bar) into one frame.
    ///
    /// Each pane is built and drawn sequentially with a scissor matching its
    /// rectangle. The cursor trail runs only for the focused pane. Geometry
    /// caching is skipped; call this on every redraw while more than one pane
    /// is visible.
    pub fn render_panes(
        &mut self,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
    ) -> Result<()> {
        self.built_generation = None;
        let opacity = self.frame_opacity();
        self.present_panes(panes, tab_bar, clear_rgb, opacity)
    }

    fn frame_opacity(&self) -> f32 {
        if self.backdrop.is_some() {
            self.options.opacity
        } else {
            1.0
        }
    }

    fn present_frame(&mut self, state: &RenderState, opacity: f32, rebuild: bool) -> Result<()> {
        let index = unsafe { self.swap_chain()?.GetCurrentBackBufferIndex() } as usize;
        let state_before = self.buffer_states[index];
        if std::env::var_os("MINA_DX12_DEBUG").is_some() {
            eprintln!(
                "mina: render {width}x{height} index {index} opacity {opacity:.2}",
                width = self.width,
                height = self.height
            );
        }

        if rebuild {
            let margin_x = self.padding.left as f32;
            let margin_y = self.padding.top as f32;
            self.text.build(
                &mut self.glyph_cache,
                state,
                &self.config.colors,
                margin_x,
                margin_y,
            )?;
        }

        let now = Instant::now();
        let (cell_width, cell_height) = self.cell_size();
        let drawn = self.text.cursor();
        let foreground = state.colors.foreground;
        let trail_frame = TrailFrame {
            surface: [self.width as f32, self.height as f32],
            cell: [cell_width as f32, cell_height as f32],
            cursor: drawn.map(|cursor| cursor.rect),
            cursor_color: drawn.map_or([foreground.r, foreground.g, foreground.b], |cursor| {
                cursor.color
            }),
            positioned_by_client: state.cursor.positioned_by_client,
        };
        let trail_quad = self.cursor_trail.update(&trail_frame, now);
        self.last_frame_at = Some(now);

        unsafe {
            self.command_allocator
                .Reset()
                .context("failed to reset the command allocator")?;
            self.command_list
                .Reset(&self.command_allocator, None::<&ID3D12PipelineState>)
                .context("failed to reset the command list")?;
        }

        let recorded = self.record(index, state_before, state, opacity, trail_quad.as_ref());
        let closed =
            unsafe { self.command_list.Close() }.context("failed to close the command list");
        let _atlas_keepalive = recorded?;
        closed?;

        unsafe {
            self.queue
                .ExecuteCommandLists(&[Some(self.command_list_base.clone())]);
            let present = self
                .swap_chain()?
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .context("failed to present the swap chain");
            if let Some(backdrop) = &self.backdrop {
                backdrop.commit()?;
            }
            self.wait_for_gpu()?;
            present?;
        }
        self.buffer_states[index] = D3D12_RESOURCE_STATE_PRESENT;

        Ok(())
    }

    fn present_panes(
        &mut self,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
        opacity: f32,
    ) -> Result<()> {
        let index = unsafe { self.swap_chain()?.GetCurrentBackBufferIndex() } as usize;
        let state_before = self.buffer_states[index];
        let now = Instant::now();
        self.last_frame_at = Some(now);

        unsafe {
            self.command_allocator
                .Reset()
                .context("failed to reset the command allocator")?;
            self.command_list
                .Reset(&self.command_allocator, None::<&ID3D12PipelineState>)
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
        let _atlas_keepalive = recorded?;
        closed?;

        unsafe {
            self.queue
                .ExecuteCommandLists(&[Some(self.command_list_base.clone())]);
            let present = self
                .swap_chain()?
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .context("failed to present the swap chain");
            if let Some(backdrop) = &self.backdrop {
                backdrop.commit()?;
            }
            self.wait_for_gpu()?;
            present?;
        }
        self.buffer_states[index] = D3D12_RESOURCE_STATE_PRESENT;

        Ok(())
    }

    /// Record one frame into the open command list. The returned upload
    /// buffers must stay alive until the frame fence has been signaled.
    fn record(
        &mut self,
        index: usize,
        state_before: D3D12_RESOURCE_STATES,
        state: &RenderState,
        opacity: f32,
        trail_quad: Option<&TrailQuad>,
    ) -> Result<Vec<ID3D12Resource>> {
        let atlas_keepalive = self
            .text
            .upload_atlases(&self.command_list, &self.glyph_cache)?;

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

        // Kitty's order: the trail goes over cell backgrounds and under glyphs
        // and the live cursor (its shader masks the cursor rectangle).
        self.text.draw_background(&self.command_list);
        if let Some(quad) = trail_quad {
            self.trail.draw(&self.command_list, quad)?;
        }
        self.text.draw_foreground(&self.command_list);

        self.transition(
            &self.back_buffers[index],
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        );

        Ok(atlas_keepalive)
    }

    fn record_panes(
        &mut self,
        index: usize,
        state_before: D3D12_RESOURCE_STATES,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        params: FrameParams,
    ) -> Result<Vec<ID3D12Resource>> {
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

        let tint = self.options.tint.unwrap_or(clear_rgb);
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

        let mut atlas_keepalive = Vec::new();
        let (cell_width, cell_height) = self.cell_size();

        // Build every pane into one instance buffer. D3D12 executes draws after
        // recording, so rebuilding/uploading per pane would make every draw
        // read the last pane's instances.
        self.text.begin_frame();
        let mut draws = Vec::with_capacity(panes.len());
        for pane in panes {
            if std::env::var_os("MINA_DX12_DEBUG").is_some() {
                eprintln!(
                    "mina: pane {}x{} at {},{} focused={}",
                    pane.rect.width, pane.rect.height, pane.rect.x, pane.rect.y, pane.focused
                );
            }
            let origin_x = pane.rect.x as f32 + self.padding.left as f32;
            let origin_y = pane.rect.y as f32 + self.padding.top as f32;
            let draw = self.text.build_pane(
                &mut self.glyph_cache,
                pane.state,
                &self.config.colors,
                origin_x,
                origin_y,
            )?;
            draws.push((pane, draw));
        }
        atlas_keepalive.extend(
            self.text
                .upload_atlases(&self.command_list, &self.glyph_cache)?,
        );
        self.text.finish_frame()?;

        let mut focused_trail = None;
        for (pane, draw) in draws {
            self.text
                .set_scissor(pane.rect.x, pane.rect.y, pane.rect.width, pane.rect.height);

            if pane.focused {
                let foreground = pane.state.colors.foreground;
                let trail_frame = TrailFrame {
                    surface: [self.width as f32, self.height as f32],
                    cell: [cell_width as f32, cell_height as f32],
                    cursor: draw.cursor.map(|cursor| cursor.rect),
                    cursor_color: draw
                        .cursor
                        .map_or([foreground.r, foreground.g, foreground.b], |cursor| {
                            cursor.color
                        }),
                    positioned_by_client: pane.state.cursor.positioned_by_client,
                };
                focused_trail = self.cursor_trail.update(&trail_frame, now);
            }

            self.text
                .draw_background_range(&self.command_list, &draw.batch_range);
            if pane.focused
                && let Some(quad) = focused_trail.as_ref()
            {
                self.trail.draw(&self.command_list, quad)?;
            }
            self.text
                .draw_foreground_range(&self.command_list, &draw.batch_range);
        }

        // Restore full-surface scissor for any later draws.
        self.text.set_scissor(0, 0, self.width, self.height);

        self.transition(
            &self.back_buffers[index],
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        );

        Ok(atlas_keepalive)
    }

    fn clear_rect(
        &self,
        rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
        rect: SurfaceRect,
        rgb: [u8; 3],
        opacity: f32,
    ) {
        let color = [
            f32::from(rgb[0]) / 255.0 * opacity,
            f32::from(rgb[1]) / 255.0 * opacity,
            f32::from(rgb[2]) / 255.0 * opacity,
            opacity,
        ];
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
            self.command_list
                .ResourceBarrier(std::slice::from_ref(&barrier));
            // The GPU does not retain the resource reference, so release the
            // temporary COM reference that the barrier description held.
            ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
        }
    }

    fn wait_for_gpu(&mut self) -> Result<()> {
        self.fence_value += 1;
        unsafe {
            self.queue
                .Signal(&self.fence, self.fence_value)
                .context("failed to signal the frame fence")?;
            if self.fence.GetCompletedValue() < self.fence_value {
                self.fence
                    .SetEventOnCompletion(self.fence_value, self.fence_event)
                    .context("failed to register the frame fence event")?;
                if WaitForSingleObject(self.fence_event, INFINITE) != WAIT_OBJECT_0 {
                    bail!("timed out waiting for the Direct3D 12 queue");
                }
            }
        }
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.wait_for_gpu();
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
            Ok(swap_chain) => match Backdrop::attach(hwnd, &swap_chain) {
                Ok(backdrop) => {
                    let tint = match options.tint {
                        Some([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
                        None => "terminal background".to_owned(),
                    };
                    eprintln!(
                        "mina: backdrop enabled: {} (opacity {:.2}, tint {tint})",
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
                        "mina: acrylic backdrop unavailable; continuing with an \
                         opaque composition surface: {err:#}"
                    );
                    return Ok((swap_chain, None));
                }
            },
            Err(err) => {
                eprintln!(
                    "mina: composition swap chain unavailable ({err:#}); \
                     falling back to an opaque window. Restart without \
                     MINA_ACRYLIC to use a normally redirected window."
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
fn os_reduced_motion() -> bool {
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
