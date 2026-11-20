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

mod text;

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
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
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGIOutput,
    IDXGISwapChain3,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{IUnknown, Interface, PCWSTR};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::font::{FontStack, GlyphCache};
use crate::terminal::render::RenderState;

use self::text::TextPipeline;

const FRAME_COUNT: usize = 2;
const TERMINAL_MARGIN: f32 = 8.0;

pub struct Renderer {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    swap_chain: IDXGISwapChain3,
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
    scale_factor: f32,
    width: u32,
    height: u32,
}

impl Renderer {
    pub fn new(window: &Window) -> Result<Self> {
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

        let swap_chain_desc = DXGI_SWAP_CHAIN_DESC1 {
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
        let hwnd = win32_hwnd(window)?;
        let swap_chain: IDXGISwapChain3 = unsafe {
            factory.CreateSwapChainForHwnd(
                &queue,
                hwnd,
                &swap_chain_desc,
                None,
                None::<&IDXGIOutput>,
            )
        }
        .context("failed to create the DXGI swap chain")?
        .cast()
        .context("the swap chain does not support IDXGISwapChain3")?;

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
        let font_px = 16.0 * scale_factor;
        let font_stack =
            FontStack::load(None, font_px).context("failed to load a terminal font")?;
        let glyph_cache = GlyphCache::new(font_stack);
        let mut text = TextPipeline::new(&device)?;
        text.set_viewport(width, height);

        Ok(Self {
            device,
            queue,
            swap_chain,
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
            scale_factor,
            width,
            height,
        })
    }

    /// Cell dimensions in physical pixels.
    pub fn cell_size(&self) -> (u32, u32) {
        let metrics = self.glyph_cache.metrics();
        (metrics.cell_width.max(1), metrics.cell_height.max(1))
    }

    /// Padding between the surface edge and the grid, in whole physical
    /// pixels so glyphs stay pixel-aligned.
    pub fn padding(&self) -> u32 {
        (TERMINAL_MARGIN * self.scale_factor).round() as u32
    }

    /// Grid dimensions that fit the given surface size.
    pub fn grid_size(&self, width: u32, height: u32) -> (u16, u16) {
        let (cell_width, cell_height) = self.cell_size();
        let margin = self.padding() as f32;
        let usable_width = (width as f32 - 2.0 * margin).max(1.0);
        let usable_height = (height as f32 - 2.0 * margin).max(1.0);
        let cols = (usable_width / cell_width as f32).floor() as u32;
        let rows = (usable_height / cell_height as f32).floor() as u32;
        (
            cols.clamp(1, u32::from(u16::MAX)) as u16,
            rows.clamp(1, u32::from(u16::MAX)) as u16,
        )
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width == self.width && height == self.height) {
            return Ok(());
        }

        // The swap chain cannot be resized while any references to its back
        // buffers are alive.
        self.wait_for_gpu()?;
        self.back_buffers.clear();

        unsafe {
            self.swap_chain.ResizeBuffers(
                FRAME_COUNT as u32,
                width,
                height,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        }
        .context("failed to resize the swap chain")?;

        let (back_buffers, rtv_handles) = create_back_buffers(
            &self.device,
            &self.swap_chain,
            &self.rtv_heap,
            self.rtv_descriptor_size,
        )?;
        self.back_buffers = back_buffers;
        self.rtv_handles = rtv_handles;
        self.buffer_states = vec![D3D12_RESOURCE_STATE_COMMON; FRAME_COUNT];
        self.width = width;
        self.height = height;
        self.text.set_viewport(width, height);
        Ok(())
    }

    pub fn render(&mut self, state: &RenderState) -> Result<()> {
        let index = unsafe { self.swap_chain.GetCurrentBackBufferIndex() } as usize;
        let state_before = self.buffer_states[index];

        let margin = self.padding() as f32;
        self.text
            .build(&mut self.glyph_cache, state, margin, margin)?;

        unsafe {
            self.command_allocator
                .Reset()
                .context("failed to reset the command allocator")?;
            self.command_list
                .Reset(&self.command_allocator, None::<&ID3D12PipelineState>)
                .context("failed to reset the command list")?;
        }

        // The list must be closed even when recording fails, or every later
        // `Reset` fails too.
        let recorded = self.record(index, state_before, state);
        let closed = unsafe { self.command_list.Close() }.context("failed to close the command list");
        let _atlas_keepalive = recorded?;
        closed?;

        unsafe {
            self.queue
                .ExecuteCommandLists(&[Some(self.command_list_base.clone())]);
            let present = self
                .swap_chain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .context("failed to present the swap chain");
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
    ) -> Result<Vec<ID3D12Resource>> {
        let atlas_keepalive = self
            .text
            .upload_atlases(&self.command_list, &self.glyph_cache)?;

        self.transition(
            &self.back_buffers[index],
            state_before,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
        );

        let background = state.colors.background;
        let clear = [
            f32::from(background.r) / 255.0,
            f32::from(background.g) / 255.0,
            f32::from(background.b) / 255.0,
            1.0,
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

        self.text.draw(&self.command_list);

        self.transition(
            &self.back_buffers[index],
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_PRESENT,
        );

        Ok(atlas_keepalive)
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
