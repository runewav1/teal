//! Native Vulkan backend for the Linux renderer.
//!
//! Synchronization follows the usual Vulkan swapchain rules:
//!
//! - one acquire semaphore per frame in flight,
//! - one render-finished semaphore per swapchain image,
//! - one fence per frame in flight,
//! - an extra fence per swapchain image so an image is never rewritten while
//!   an older submission that used it is still in flight. The frame fence is
//!   still the one recycled by the next frame in that slot.
//!
//! Atlas, cell-background, and terminal-image uploads are submitted on the
//! queue and waited before the frame command buffer when anything changed.
//! Replacing a terminal image's resident set waits the device idle so no older
//! frame can sample a destroyed texture or descriptor set, mirroring the
//! cell-bg growth discipline. Steady-state frames with no dirty uploads submit
//! no uploads.
//!
//! Set `TEAL_VULKAN_DEBUG=1` to print the selected device, format, extent, and
//! composite alpha at startup, plus image layer counts when placements change.
//! Set `TEAL_VULKAN_VALIDATION=1` to enable `VK_LAYER_KHRONOS_validation` and
//! its debug-utils messenger when available; messages are printed to stderr.
//! Set `TEAL_FRAME_DUMP=<path>` to write the first frame containing glyph text
//! as a binary PPM (P6) for verification; an empty pre-prompt frame is skipped
//! so the dump has content. Set `TEAL_LINUX_FORCE_COMPOSITE=1` to plan every
//! pane through the isolated-layer path for headless frame-dump checks.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_void};
use std::io::Write as _;
use std::mem::size_of;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail, ensure};
use ash::khr;
use ash::vk;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::Window;

use super::PanePlan;
use super::composite::{BlurKernel, BlurPasses, blur_scale};
use super::image::ImageDraws;
use super::text::{BatchKind, Instance, Layer, TextFrame};
use crate::font::{AtlasKind, DirtyRegion, GlyphCache, PAGE_SIZE};
use crate::renderer::SurfaceRect;
use crate::renderer::TabBarFrame;
use crate::renderer::cursor_trail::TrailQuad;
use crate::renderer::effects::RoundedMask;
use crate::terminal::kitty::graphics_command::Format;
use crate::terminal::kitty::graphics_pixel::rgba_from_format;
use crate::terminal::render::{ImageLayer, ImagePixels};

/// Frames the CPU may record ahead of the GPU.
const FRAMES_IN_FLIGHT: usize = 2;

/// Formats ordered by preference. Color-space selection picks
/// `SRGB_NONLINEAR` when it is offered for the same format.
const FORMAT_PREFERENCES: [vk::Format; 4] = [
    vk::Format::B8G8R8A8_SRGB,
    vk::Format::R8G8B8A8_SRGB,
    vk::Format::B8G8R8A8_UNORM,
    vk::Format::R8G8B8A8_UNORM,
];

const VERTEX_SHADER: &[u8] = include_bytes!("shaders/text.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/text.frag.spv");
const IMAGE_VERTEX_SHADER: &[u8] = include_bytes!("shaders/image.vert.spv");
const IMAGE_FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/image.frag.spv");
const TRAIL_VERTEX_SHADER: &[u8] = include_bytes!("shaders/trail.vert.spv");
const TRAIL_FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/trail.frag.spv");
const BLUR_VERTEX_SHADER: &[u8] = include_bytes!("shaders/blur.vert.spv");
const BLUR_FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/blur.frag.spv");
const COMPOSITE_VERTEX_SHADER: &[u8] = include_bytes!("shaders/composite.vert.spv");
const COMPOSITE_FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/composite.frag.spv");

/// Mirrors the GLSL push-constant block. Keep the field order in sync with
/// `src/renderer/linux/shaders/text.{vert,frag}`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PushConstants {
    position_scale: [f32; 2],
    atlas_mode: u32,
    overlay_rgba: u32,
    draw_origin: [f32; 2],
    draw_scale: f32,
    padding_extend: u32,
    cell_size: [f32; 2],
    grid_size: [u32; 2],
    scroll_offset: u32,
    use_linear: u32,
    srgb_target: u32,
    cell_origin_y: u32,
}

/// Push constants for one terminal image quad. Keep in sync with
/// `src/renderer/linux/shaders/image.{vert,frag}`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImagePushConstants {
    dst_rect: [f32; 4],
    src_rect: [f32; 4],
    position_scale: [f32; 2],
    texel_size: [f32; 2],
    alpha: f32,
    srgb_target: u32,
}

/// Push constants for the cursor trail. Keep in sync with
/// `src/renderer/linux/shaders/trail.{vert,frag}`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TrailPushConstants {
    corners01: [f32; 4],
    corners23: [f32; 4],
    cursor_rect: [f32; 4],
    color: [f32; 4],
    position_scale: [f32; 2],
    padding: [f32; 2],
    srgb_target: u32,
    _pad: u32,
}

/// Push constants for one backdrop-blur pass. Keep in sync with
/// `src/renderer/linux/shaders/blur.{vert,frag}`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BlurPushConstants {
    rect: [f32; 4],
    position_scale: [f32; 2],
    inverse_source_size: [f32; 2],
    last_center: [f32; 2],
    axis: [f32; 2],
    source_scale: f32,
    center_weight: f32,
    pair_count: f32,
    _pad: u32,
    pairs: [[f32; 4]; 4],
}

/// Push constants for one pane composite. Keep in sync with
/// `src/renderer/linux/shaders/composite.{vert,frag}`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CompositePushConstants {
    rect: [f32; 4],
    radii: [f32; 4],
    position_scale: [f32; 2],
    strength: f32,
    inverse_blur_scale: f32,
    has_layer: u32,
    opacity: f32,
    blur_last_center: [f32; 2],
    layer_dim: [f32; 4],
    srgb_target: u32,
    border_rgb: [f32; 3],
    window_clear: [f32; 4],
    border_widths: [f32; 4],
}

/// Debug-utils messenger kept alive while validation is enabled.
struct Validation {
    debug_utils: ash::ext::debug_utils::Instance,
    messenger: vk::DebugUtilsMessengerEXT,
}

/// Print validation-layer messages when `TEAL_VULKAN_VALIDATION` is set.
///
/// Warnings and errors are forwarded to stderr; informational and verbose
/// messages are ignored.
unsafe extern "system" fn vulkan_debug_callback(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _types: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user_data: *mut c_void,
) -> vk::Bool32 {
    let level = if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
        "error"
    } else if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::WARNING) {
        "warning"
    } else {
        return vk::FALSE;
    };
    // SAFETY: Vulkan passes a valid callback-data pointer for the duration of
    // the callback.
    let Some(data) = (unsafe { data.as_ref() }) else {
        return vk::FALSE;
    };
    let message = if data.p_message.is_null() {
        Cow::Borrowed("(no message)")
    } else {
        // SAFETY: `p_message` is a NUL-terminated string for the duration of
        // the callback.
        unsafe { CStr::from_ptr(data.p_message) }.to_string_lossy()
    };
    eprintln!("teal: Vulkan validation {level}: {message}");
    vk::FALSE
}

/// One GPU texture with its cached descriptor set.
struct Texture {
    device: ash::Device,
    pool: vk::DescriptorPool,
    image: vk::Image,
    view: vk::ImageView,
    memory: vk::DeviceMemory,
    set: vk::DescriptorSet,
    layout: vk::ImageLayout,
}

impl Drop for Texture {
    fn drop(&mut self) {
        // SAFETY: the texture owns these handles and the descriptor pool and
        // device outlive every texture (the renderer clears textures before
        // destroying the pool/device).
        unsafe {
            if self.set != vk::DescriptorSet::null() {
                let _ = self.device.free_descriptor_sets(self.pool, &[self.set]);
            }
            if self.view != vk::ImageView::null() {
                self.device.destroy_image_view(self.view, None);
            }
            if self.image != vk::Image::null() {
                self.device.destroy_image(self.image, None);
            }
            if self.memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.memory, None);
            }
        }
    }
}

struct AtlasTexture {
    kind: AtlasKind,
    page: u32,
    texture: Texture,
}

/// Host-visible staging buffer. Dropping it frees the buffer.
struct OwnedBuffer {
    device: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
}

impl Drop for OwnedBuffer {
    fn drop(&mut self) {
        // SAFETY: the buffer owns both handles and the device outlives every
        // buffer retained by the renderer.
        unsafe {
            if self.buffer != vk::Buffer::null() {
                self.device.destroy_buffer(self.buffer, None);
            }
            if self.memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.memory, None);
            }
        }
    }
}

struct SlotResources {
    /// One instance buffer per frame slot, sized to the largest frame seen.
    instances: Option<OwnedBuffer>,
    instance_capacity: usize,
    /// Identity of the assembled frame already copied into `instances`.
    instance_identity: Option<u64>,
    /// Staging buffers referenced by the slot's last submitted frame.
    staging: Vec<OwnedBuffer>,
}

struct CellTexture {
    texture: Texture,
    /// Rounded-up bitmap capacity in cells: `(width, height)`.
    capacity: (u32, u32),
}

/// One decoded terminal image texture, keyed by the content generation.
struct ImageTexture {
    generation: u64,
    width: u32,
    height: u32,
    texture: Texture,
    /// Whether the pixels reached the queue and the layout is sampleable.
    uploaded: bool,
}

/// One pane's cell-color bitmap packed into a horizontal band of the shared
/// cell texture.
#[derive(Clone, Copy)]
struct CellBand {
    pane: usize,
    y: u32,
    cols: u32,
    rows: u32,
    bg_index: usize,
}

struct AtlasUploadJob {
    kind: AtlasKind,
    page: u32,
    dirty: Option<DirtyRegion>,
}

/// Offscreen surfaces shared by every composited pane in a frame.
struct Compositor {
    device: ash::Device,
    pool: vk::DescriptorPool,
    below: Texture,
    filtered: [Texture; 2],
    /// Holds the layer view alive; draws sample it through the descriptor set.
    _layer: Texture,
    layer_pass: vk::RenderPass,
    blur_pass: vk::RenderPass,
    layer_framebuffer: vk::Framebuffer,
    blur_framebuffers: [vk::Framebuffer; 2],
    composite_set: vk::DescriptorSet,
    /// Allocated surface size; a later smaller window keeps these textures.
    surface: vk::Extent2D,
    filtered_extent: vk::Extent2D,
    /// Largest filtered texture allocated (smaller scale means more pixels).
    filtered_scale: u32,
}

impl Drop for Compositor {
    fn drop(&mut self) {
        // SAFETY: the renderer waits the device idle before replacing or
        // dropping the compositor, so no submission uses these objects.
        unsafe {
            self.device
                .destroy_framebuffer(self.layer_framebuffer, None);
            for framebuffer in self.blur_framebuffers {
                self.device.destroy_framebuffer(framebuffer, None);
            }
            self.device.destroy_render_pass(self.layer_pass, None);
            self.device.destroy_render_pass(self.blur_pass, None);
            self.device
                .free_descriptor_sets(self.pool, &[self.composite_set])
                .ok();
        }
    }
}

pub(crate) struct Vulkan {
    /// Kept alive for the lifetime of the instance/device: ash's dispatch
    /// tables point into the loader library owned by `Entry`.
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_fn: khr::surface::Instance,
    surface: vk::SurfaceKHR,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_fn: khr::swapchain::Device,

    command_pool: vk::CommandPool,
    command_buffers: Vec<vk::CommandBuffer>,
    /// Dedicated command buffer for texture uploads. Uploads are submitted and
    /// waited before the frame is recorded.
    upload_command_buffer: vk::CommandBuffer,
    upload_fence: vk::Fence,

    image_available: Vec<vk::Semaphore>,
    render_finished: Vec<vk::Semaphore>,
    in_flight_fences: Vec<vk::Fence>,
    images_in_flight: Vec<vk::Fence>,
    frame: usize,
    slots: Vec<SlotResources>,

    swapchain: vk::SwapchainKHR,
    swapchain_images: Vec<vk::Image>,
    image_views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
    surface_format: vk::SurfaceFormatKHR,
    extent: vk::Extent2D,
    composite_alpha: vk::CompositeAlphaFlagsKHR,
    /// Whether the swapchain uses a translucent composite alpha. The value is
    /// baked into the swapchain, so changing it goes through
    /// [`Self::set_translucent`] and recreates the swapchain.
    translucent: bool,
    requested_width: u32,
    requested_height: u32,
    /// Set when a swapchain recreate failed after the old one was released.
    /// The next resize/render retries instead of presenting a null swapchain.
    needs_recreate: bool,

    render_pass: vk::RenderPass,
    load_render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
    glyph_pipeline: vk::Pipeline,
    solid_pipeline: vk::Pipeline,
    opaque_pipeline: vk::Pipeline,
    image_pipeline: vk::Pipeline,
    trail_pipeline: vk::Pipeline,
    blur_pipeline: vk::Pipeline,
    composite_pipeline: vk::Pipeline,
    /// Same shaders as `composite_pipeline`, with premultiplied blending for
    /// the layer-only fast path.
    composite_layer_pipeline: vk::Pipeline,
    /// The trail pipeline has no descriptor sets, so it uses its own layout.
    trail_pipeline_layout: vk::PipelineLayout,
    blur_pipeline_layout: vk::PipelineLayout,
    composite_pipeline_layout: vk::PipelineLayout,

    descriptor_set_layout: vk::DescriptorSetLayout,
    composite_set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    compositor: Option<Compositor>,
    nearest_sampler: vk::Sampler,
    linear_sampler: vk::Sampler,
    /// Bound for solid-only draws, which still declare the atlas bindings.
    dummy_texture: Option<Texture>,
    atlas_textures: Vec<AtlasTexture>,
    cell_texture: Option<CellTexture>,
    image_textures: Vec<ImageTexture>,

    /// Whether the first-frame PPM dump has been attempted.
    frame_dumped: bool,
    /// Validation debug messenger, present only when requested at startup.
    validation: Option<Validation>,
    /// Layer counts printed by the last `TEAL_VULKAN_DEBUG` image log.
    last_image_layers: Option<(usize, usize, usize)>,
}

impl Vulkan {
    pub(crate) fn new(window: &Window, translucent: bool) -> Result<Self> {
        let display_handle = window
            .display_handle()
            .context("failed to get the windowing system's display handle")?
            .as_raw();
        let window_handle = window
            .window_handle()
            .context("failed to get the native window handle")?
            .as_raw();

        // SAFETY: loading the Vulkan loader has no borrowed arguments. The
        // returned Entry owns the loader library and is stored in `Self`.
        let entry = unsafe { ash::Entry::load() }.context("failed to load the Vulkan loader")?;

        let extensions =
            ash_window::enumerate_required_extensions(display_handle).map_err(|err| {
                anyhow!("the windowing system has no Vulkan surface extension: {err:?}")
            })?;
        let mut extension_ptrs = extensions.to_vec();
        let mut layer_names: Vec<*const c_char> = Vec::new();
        let mut debug_utils_enabled = false;
        if std::env::var_os("TEAL_VULKAN_VALIDATION").is_some() {
            // SAFETY: enumerating instance layer properties only reads loader
            // state; the returned properties borrow nothing from the caller.
            let layers = unsafe { entry.enumerate_instance_layer_properties() }.unwrap_or_default();
            let validation_available = layers.iter().any(|layer| {
                // SAFETY: the Vulkan loader reports NUL-terminated layer names.
                unsafe { CStr::from_ptr(layer.layer_name.as_ptr()) }.to_bytes()
                    == b"VK_LAYER_KHRONOS_validation"
            });
            if validation_available {
                layer_names.push(c"VK_LAYER_KHRONOS_validation".as_ptr());
            } else {
                eprintln!(
                    "teal: TEAL_VULKAN_VALIDATION is set but VK_LAYER_KHRONOS_validation is not \
                     available; continuing without validation"
                );
            }

            // Debug utils is an instance extension, so it must be enabled at
            // instance creation before a messenger can be installed.
            // SAFETY: enumerating instance extension properties only reads
            // loader state.
            let available =
                unsafe { entry.enumerate_instance_extension_properties(None) }.unwrap_or_default();
            debug_utils_enabled = available.iter().any(|extension| {
                // SAFETY: the Vulkan loader reports NUL-terminated extension
                // names.
                unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) }.to_bytes()
                    == ash::ext::debug_utils::NAME.to_bytes()
            });
            if debug_utils_enabled {
                extension_ptrs.push(ash::ext::debug_utils::NAME.as_ptr());
            }
        }

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"teal")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"teal")
            .api_version(vk::API_VERSION_1_0);
        let instance_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_layer_names(&layer_names)
            .enabled_extension_names(&extension_ptrs);
        // SAFETY: `instance_info` only borrows locals that outlive this call;
        // `extension_ptrs` contains valid NUL-terminated extension names from
        // ash-window (and debug utils when enabled), and `layer_names` contains
        // the loader-reported validation layer name when it was requested.
        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .map_err(|err| anyhow!("failed to create the Vulkan instance: {err:?}"))?;

        let validation = if debug_utils_enabled {
            // SAFETY: the debug-utils extension was enabled on the instance
            // above, so the dispatch table can be loaded.
            let debug_utils = ash::ext::debug_utils::Instance::new(&entry, &instance);
            let create_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
                .message_severity(
                    vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                        | vk::DebugUtilsMessageSeverityFlagsEXT::ERROR,
                )
                .message_type(
                    vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                        | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                        | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
                )
                .pfn_user_callback(Some(vulkan_debug_callback));
            // SAFETY: the create info is valid for the enabled extension and
            // the callback has the signature required by
            // `PFN_vkDebugUtilsMessengerCallbackEXT`.
            match unsafe { debug_utils.create_debug_utils_messenger(&create_info, None) } {
                Ok(messenger) => Some(Validation {
                    debug_utils,
                    messenger,
                }),
                Err(err) => {
                    eprintln!(
                        "teal: failed to install the Vulkan debug messenger ({err:?}); \
                         continuing without validation messages"
                    );
                    None
                }
            }
        } else {
            None
        };

        // SAFETY: the instance was created with the surface extensions for
        // this display handle, and the window/display handles are valid for
        // the window, which the application keeps alive across the renderer's
        // lifetime.
        let surface = match unsafe {
            ash_window::create_surface(&entry, &instance, display_handle, window_handle, None)
        } {
            Ok(surface) => surface,
            Err(err) => {
                // SAFETY: no surface exists yet and the instance is not used
                // after this failure path. The debug messenger is destroyed
                // before the instance that owns it.
                unsafe {
                    if let Some(validation) = &validation {
                        validation
                            .debug_utils
                            .destroy_debug_utils_messenger(validation.messenger, None);
                    }
                    instance.destroy_instance(None);
                }
                return Err(anyhow!(
                    "failed to create the Vulkan window surface: {err:?}"
                ));
            }
        };

        let surface_fn = khr::surface::Instance::new(&entry, &instance);
        let (physical_device, queue_family_index) =
            pick_physical_device(&instance, &surface_fn, surface)?;

        let priorities = [1.0f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities);
        let device_extension_ptrs = [khr::swapchain::NAME.as_ptr()];
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_info))
            .enabled_extension_names(&device_extension_ptrs);
        // SAFETY: the queue index came from this physical device and the
        // device extension is the one checked by `pick_physical_device`.
        let device = unsafe { instance.create_device(physical_device, &device_info, None) }
            .map_err(|err| anyhow!("failed to create the Vulkan device: {err:?}"))?;
        // SAFETY: the queue family was created with one queue at index 0.
        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
        let swapchain_fn = khr::swapchain::Device::new(&instance, &device);

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: the pool belongs to the graphics queue family used above.
        let command_pool = unsafe { device.create_command_pool(&pool_info, None) }
            .map_err(|err| anyhow!("failed to create the Vulkan command pool: {err:?}"))?;

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count((FRAMES_IN_FLIGHT + 1) as u32);
        // SAFETY: the pool is valid and the requested count is small.
        let mut command_buffers = unsafe { device.allocate_command_buffers(&alloc_info) }
            .map_err(|err| anyhow!("failed to allocate Vulkan command buffers: {err:?}"))?;
        let upload_command_buffer = command_buffers
            .pop()
            .expect("allocated upload command buffer");

        let size = window.inner_size();
        let requested_width = size.width.max(1);
        let requested_height = size.height.max(1);
        let swapchain = create_swapchain_resources(
            &surface_fn,
            &swapchain_fn,
            &device,
            physical_device,
            surface,
            vk::Extent2D {
                width: requested_width,
                height: requested_height,
            },
            translucent,
        )?;

        let mut image_available = Vec::with_capacity(FRAMES_IN_FLIGHT);
        let mut in_flight_fences = Vec::with_capacity(FRAMES_IN_FLIGHT);
        for _ in 0..FRAMES_IN_FLIGHT {
            image_available.push(create_semaphore(&device)?);
            in_flight_fences.push(create_fence(&device, true)?);
        }

        if std::env::var_os("TEAL_VULKAN_DEBUG").is_some() {
            // SAFETY: the physical device came from this instance.
            let properties = unsafe { instance.get_physical_device_properties(physical_device) };
            // SAFETY: Vulkan initializes `device_name` as a NUL-terminated
            // string.
            let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) };
            eprintln!(
                "teal: Vulkan device {} format {} extent {}x{} composite {:#x}",
                name.to_string_lossy(),
                swapchain.format.format.as_raw(),
                swapchain.extent.width,
                swapchain.extent.height,
                swapchain.composite_alpha.as_raw(),
            );
        }

        let descriptor_set_layout = create_descriptor_set_layout(&device)?;
        let composite_set_layout = create_composite_set_layout(&device)?;
        let descriptor_pool = create_descriptor_pool(&device)?;
        let nearest_sampler = create_sampler(&device, true)?;
        let linear_sampler = create_sampler(&device, false)?;
        let blur_pipeline_layout = create_pipeline_layout(
            &device,
            descriptor_set_layout,
            size_of::<BlurPushConstants>() as u32,
        )?;
        let composite_pipeline_layout = create_pipeline_layout(
            &device,
            composite_set_layout,
            size_of::<CompositePushConstants>() as u32,
        )?;
        let upload_fence = create_fence(&device, false)?;
        let slots = (0..FRAMES_IN_FLIGHT)
            .map(|_| SlotResources {
                instances: None,
                instance_capacity: 0,
                instance_identity: None,
                staging: Vec::new(),
            })
            .collect();

        let mut vk = Self {
            _entry: entry,
            instance,
            surface_fn,
            surface,
            physical_device,
            device,
            queue,
            swapchain_fn,
            command_pool,
            command_buffers,
            upload_command_buffer,
            upload_fence,
            image_available,
            render_finished: swapchain.render_finished,
            in_flight_fences,
            images_in_flight: vec![vk::Fence::null(); swapchain.images.len()],
            frame: 0,
            slots,
            swapchain: swapchain.swapchain,
            swapchain_images: swapchain.images,
            image_views: swapchain.views,
            framebuffers: Vec::new(),
            surface_format: swapchain.format,
            extent: swapchain.extent,
            composite_alpha: swapchain.composite_alpha,
            translucent,
            requested_width,
            requested_height,
            needs_recreate: false,
            render_pass: vk::RenderPass::null(),
            load_render_pass: vk::RenderPass::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            glyph_pipeline: vk::Pipeline::null(),
            solid_pipeline: vk::Pipeline::null(),
            opaque_pipeline: vk::Pipeline::null(),
            image_pipeline: vk::Pipeline::null(),
            trail_pipeline: vk::Pipeline::null(),
            blur_pipeline: vk::Pipeline::null(),
            composite_pipeline: vk::Pipeline::null(),
            composite_layer_pipeline: vk::Pipeline::null(),
            trail_pipeline_layout: vk::PipelineLayout::null(),
            blur_pipeline_layout,
            composite_pipeline_layout,
            descriptor_set_layout,
            composite_set_layout,
            descriptor_pool,
            compositor: None,
            nearest_sampler,
            linear_sampler,
            dummy_texture: None,
            atlas_textures: Vec::new(),
            cell_texture: None,
            image_textures: Vec::new(),
            frame_dumped: false,
            validation,
            last_image_layers: None,
        };
        vk.create_dummy_texture()?;
        vk.create_render_targets()?;
        Ok(vk)
    }

    /// Recreate the surface when the window's physical size changes.
    pub(crate) fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            // Zero-sized surfaces have no presentable extent. The host skips
            // rendering while minimized; keep the last usable swapchain.
            return Ok(());
        }
        if (width, height) == (self.requested_width, self.requested_height) && !self.needs_recreate
        {
            return Ok(());
        }
        self.requested_width = width;
        self.requested_height = height;
        self.recreate_swapchain()
    }

    /// Switch the swapchain between a translucent and an opaque composite
    /// alpha.
    ///
    /// The composite alpha is fixed when a swapchain is created, so a change
    /// goes through [`Self::recreate_swapchain`] (which waits the device idle
    /// before releasing the old surface). Returns `Ok(())` without touching
    /// Vulkan when the requested choice already matches.
    pub(crate) fn set_translucent(&mut self, translucent: bool) -> Result<()> {
        if self.translucent == translucent {
            return Ok(());
        }
        self.translucent = translucent;
        self.recreate_swapchain()?;
        // Keep the startup debug line honest: report the composite alpha the
        // recreated swapchain actually selected (the requested PRE_MULTIPLIED
        // may fall back to OPAQUE on compositors that do not support it).
        if std::env::var_os("TEAL_VULKAN_DEBUG").is_some() {
            eprintln!(
                "teal: Vulkan swapchain recreated format {} extent {}x{} composite {:#x}",
                self.surface_format.format.as_raw(),
                self.extent.width,
                self.extent.height,
                self.composite_alpha.as_raw(),
            );
        }
        Ok(())
    }

    /// Drop atlas textures after the glyph cache's CPU atlas was replaced.
    pub(crate) fn invalidate_atlases(&mut self) -> Result<()> {
        // SAFETY: waiting the device idle guarantees no in-flight command
        // buffer still samples an atlas texture.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
        self.atlas_textures.clear();
        Ok(())
    }

    /// Render one frame built by [`super::text::build_frame`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_panes(
        &mut self,
        frame: &mut TextFrame,
        cache: &GlyphCache,
        plans: &[PanePlan],
        image_draws: &[ImageDraws],
        pane_trails: &[Option<TrailQuad>],
        hopping_trail: Option<&TrailQuad>,
        image_sources: &HashMap<u64, &ImagePixels>,
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
        opacity: f32,
    ) -> Result<()> {
        if self.needs_recreate {
            self.recreate_swapchain()?;
        }
        if self.extent.width == 0 || self.extent.height == 0 {
            return Ok(());
        }

        let slot = self.frame;
        let fence = self.in_flight_fences[slot];
        // SAFETY: `fence` is a valid fence created with SIGNALED, and waiting
        // for it is the standard way to recycle a frame slot.
        unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
            .map_err(|err| anyhow!("failed to wait for the Vulkan frame fence: {err:?}"))?;
        // Recycle staging buffers from the slot's previous submission.
        self.slots[slot].staging.clear();

        let acquire = unsafe {
            self.swapchain_fn.acquire_next_image(
                self.swapchain,
                u64::MAX,
                self.image_available[slot],
                vk::Fence::null(),
            )
        };
        let (image_index, acquired_suboptimal) = match acquire {
            Ok(result) => result,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain()?;
                return Ok(());
            }
            Err(err) => {
                return Err(anyhow!(
                    "failed to acquire the next Vulkan swapchain image: {err:?}"
                ));
            }
        };
        let image_index = image_index as usize;
        if image_index >= self.swapchain_images.len() || image_index >= self.render_finished.len() {
            bail!("Vulkan returned an out-of-range swapchain image index");
        }

        // The image may still be referenced by an older submission in the
        // other frame slot. Waiting its recorded fence keeps that submission's
        // render-finished semaphore and image writes valid.
        let prior_use = self.images_in_flight[image_index];
        if prior_use != vk::Fence::null() {
            // SAFETY: `prior_use` is either null or a valid fence created by
            // this renderer and not yet destroyed.
            unsafe { self.device.wait_for_fences(&[prior_use], true, u64::MAX) }
                .map_err(|err| anyhow!("failed to wait for a reused Vulkan image: {err:?}"))?;
        }
        self.images_in_flight[image_index] = fence;
        // SAFETY: the fence was just waited or is the current slot's fence and
        // is safe to reset before resubmission.
        unsafe { self.device.reset_fences(&[fence]) }
            .map_err(|err| anyhow!("failed to reset the Vulkan frame fence: {err:?}"))?;

        // Pack each pane's cell-color bitmap into a band of the shared texture.
        let bands = self.cell_bands(frame);
        self.prepare_image_textures(image_sources)?;
        self.ensure_cell_texture(&bands)?;
        self.upload_textures(cache, frame, &bands, image_sources)?;
        // A skipped acquire leaves dirty regions pending for the next frame.
        frame.pending_uploads.clear();
        self.log_image_layers(image_draws);

        let (bg_base, bg_instances) = self.build_bg_instances(frame, &bands);
        self.upload_instances(slot, frame, &bg_instances)?;

        let needs_isolation = plans.iter().any(|plan| plan.composite.is_some());
        let blur_scale = plans
            .iter()
            .filter_map(|plan| plan.composite.as_ref())
            .filter(|composite| composite.blur.enabled())
            .map(|composite| blur_scale(composite.blur.radius()))
            .min();
        self.prepare_compositor(needs_isolation, blur_scale)?;

        let dump = self.create_dump_buffer(frame)?;
        let command_buffer = self.command_buffers[slot];
        self.record_frame(
            command_buffer,
            slot,
            image_index,
            frame,
            plans,
            image_draws,
            pane_trails,
            hopping_trail,
            tab_bar,
            clear_rgb,
            opacity,
            &bands,
            bg_base,
            dump.as_ref(),
        )?;

        let wait_semaphores = [self.image_available[slot]];
        let signal_semaphores = [self.render_finished[image_index]];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let command_buffers = [command_buffer];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_semaphores)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&command_buffers)
            .signal_semaphores(&signal_semaphores);
        // SAFETY: the command buffer was recorded for this queue family, the
        // wait semaphore was signaled by the acquire above, and the signal
        // semaphore is the one paired with this swapchain image.
        unsafe { self.device.queue_submit(self.queue, &[submit], fence) }
            .map_err(|err| anyhow!("failed to submit the Vulkan frame: {err:?}"))?;

        let swapchains = [self.swapchain];
        let image_indices = [image_index as u32];
        let present_info = vk::PresentInfoKHR::default()
            .wait_semaphores(&signal_semaphores)
            .swapchains(&swapchains)
            .image_indices(&image_indices);
        // SAFETY: `present_info` only borrows the local handles above, and the
        // swapchain is valid until `recreate_swapchain` waits the device idle.
        let present = unsafe { self.swapchain_fn.queue_present(self.queue, &present_info) };

        // The dump must observe the finished image, so wait this frame's
        // fence before mapping. This is a debug path only.
        if let Some(dump) = dump {
            if let Err(err) = self.finish_frame_dump(fence, &dump) {
                eprintln!("teal: failed to write the frame dump: {err:#}");
            }
            self.frame_dumped = true;
        }

        match present {
            Ok(present_suboptimal) => {
                // The image was presented, but the surface no longer matches
                // the swapchain (or an acquire already reported it suboptimal).
                // Recreate before the next frame.
                if acquired_suboptimal || present_suboptimal {
                    self.recreate_swapchain()?;
                }
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain()?;
            }
            Err(err) => {
                return Err(anyhow!("failed to present the Vulkan frame: {err:?}"));
            }
        }

        self.frame = (self.frame + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    fn cell_bands(&self, frame: &TextFrame) -> Vec<CellBand> {
        let mut bands = Vec::new();
        let mut used_width = 0;
        let mut used_height = 0;
        for (pane, draw) in frame.panes.iter().enumerate() {
            let Some(bg_index) = draw.bg_index else {
                continue;
            };
            let cols = u32::from(draw.bg_cols);
            let rows = u32::from(draw.bg_rows);
            if cols == 0 || rows == 0 {
                continue;
            }
            bands.push(CellBand {
                pane,
                y: used_height,
                cols,
                rows,
                bg_index,
            });
            used_width = used_width.max(cols);
            used_height = used_height.saturating_add(rows);
        }
        bands
    }

    fn ensure_cell_texture(&mut self, bands: &[CellBand]) -> Result<()> {
        if bands.is_empty() {
            return Ok(());
        }
        let width = bands.iter().map(|band| band.cols).max().unwrap_or(1).max(1);
        let height = bands.iter().map(|band| band.rows).sum::<u32>().max(1);
        let needed = (width, height);
        if let Some(cell) = &self.cell_texture
            && cell.capacity.0 >= needed.0
            && cell.capacity.1 >= needed.1
        {
            return Ok(());
        }

        // Replacing the shared bitmap while an earlier frame still samples it
        // would change that frame's contents. Wait like the DX12 growth path.
        // SAFETY: device idle makes every in-flight use complete before the
        // texture and its descriptor set are destroyed.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
        let previous = self
            .cell_texture
            .as_ref()
            .map_or((1, 1), |cell| cell.capacity);
        self.cell_texture = None;

        let capacity = (
            width.max(previous.0).next_power_of_two().max(1),
            height.max(previous.1).next_power_of_two().max(1),
        );
        let texture = self.create_texture(
            capacity.0,
            capacity.1,
            vk::Format::R8G8B8A8_SRGB,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        self.cell_texture = Some(CellTexture { texture, capacity });
        Ok(())
    }

    /// Match the resident image textures to this frame's decoded generations.
    ///
    /// A different set means an older frame may still sample a texture that is
    /// about to be destroyed, so wait the device idle exactly like the cell-bg
    /// growth path. Pixels are uploaded later by [`Self::upload_textures`].
    fn prepare_image_textures(&mut self, sources: &HashMap<u64, &ImagePixels>) -> Result<()> {
        let current = self.image_textures.len() == sources.len()
            && self.image_textures.iter().all(|texture| {
                texture.uploaded
                    && sources.get(&texture.generation).is_some_and(|pixels| {
                        pixels.width == texture.width && pixels.height == texture.height
                    })
            });
        if current {
            return Ok(());
        }
        if self.image_textures.is_empty() && sources.is_empty() {
            return Ok(());
        }

        // SAFETY: device idle makes every in-flight frame complete before the
        // old textures and their descriptor sets are destroyed.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
        // Panning across a tile boundary should upload only the new tiles.
        self.image_textures.retain(|texture| {
            texture.uploaded
                && sources.get(&texture.generation).is_some_and(|pixels| {
                    pixels.width == texture.width && pixels.height == texture.height
                })
        });

        for (&generation, pixels) in sources {
            if pixels.width == 0
                || pixels.height == 0
                || self
                    .image_textures
                    .iter()
                    .any(|t| t.generation == generation)
            {
                continue;
            }
            let texture = self.create_texture(
                pixels.width,
                pixels.height,
                vk::Format::R8G8B8A8_SRGB,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?;
            self.image_textures.push(ImageTexture {
                generation,
                width: pixels.width,
                height: pixels.height,
                texture,
                uploaded: false,
            });
        }
        Ok(())
    }

    fn build_bg_instances(&self, frame: &TextFrame, bands: &[CellBand]) -> (u32, Vec<Instance>) {
        let Some(cell) = &self.cell_texture else {
            return (frame.instances.len() as u32, Vec::new());
        };
        let capacity = [cell.capacity.0.max(1) as f32, cell.capacity.1.max(1) as f32];
        let mut instances = Vec::with_capacity(bands.len());
        for band in bands {
            let draw = &frame.panes[band.pane];
            instances.push(Instance {
                position: [0.0, 0.0],
                size: [
                    band.cols as f32 * draw.cell_size[0],
                    band.rows as f32 * draw.cell_size[1],
                ],
                uv: [
                    0.0,
                    band.y as f32 / capacity[1],
                    band.cols as f32 / capacity[0],
                    (band.y + band.rows) as f32 / capacity[1],
                ],
                color: [255, 255, 255, 255],
            });
        }
        (frame.instances.len() as u32, instances)
    }

    /// Print the drawn image-quad count per layer when `TEAL_VULKAN_DEBUG` is
    /// set. Only changes are printed so steady frames stay quiet.
    fn log_image_layers(&mut self, image_draws: &[ImageDraws]) {
        if std::env::var_os("TEAL_VULKAN_DEBUG").is_none() {
            return;
        }
        let (mut below_background, mut below_text, mut above_text) = (0usize, 0usize, 0usize);
        for draws in image_draws {
            for quad in &draws.quads {
                // Only quads with an uploaded texture are actually drawn.
                let ready = self
                    .image_textures
                    .iter()
                    .any(|texture| texture.generation == quad.generation && texture.uploaded);
                if !ready {
                    continue;
                }
                match quad.layer {
                    ImageLayer::BelowBackground => below_background += 1,
                    ImageLayer::BelowText => below_text += 1,
                    ImageLayer::AboveText => above_text += 1,
                }
            }
        }
        let counts = (below_background, below_text, above_text);
        if self.last_image_layers == Some(counts)
            || (counts == (0, 0, 0) && self.last_image_layers.is_none())
        {
            return;
        }
        self.last_image_layers = Some(counts);
        eprintln!(
            "teal: image layers below_background={below_background} below_text={below_text} \
             above_text={above_text} total={}",
            below_background + below_text + above_text
        );
    }

    fn create_dump_buffer(&self, frame: &TextFrame) -> Result<Option<OwnedBuffer>> {
        if self.frame_dumped || std::env::var_os("TEAL_FRAME_DUMP").is_none() {
            return Ok(None);
        }
        // The host may render an empty grid before the shell has printed its
        // prompt. Wait for the first frame with actual glyph text so the dump
        // is useful for verification.
        if !frame.batches.iter().any(|batch| batch.layer == Layer::Text) {
            return Ok(None);
        }
        let bytes = u64::from(self.extent.width)
            .saturating_mul(u64::from(self.extent.height))
            .saturating_mul(4);
        Ok(Some(self.create_host_buffer(
            bytes.max(4),
            vk::BufferUsageFlags::TRANSFER_DST,
        )?))
    }

    fn finish_frame_dump(&mut self, fence: vk::Fence, buffer: &OwnedBuffer) -> Result<()> {
        // SAFETY: the submission that wrote the buffer signals `fence`; the
        // caller has not reset or reused it yet.
        unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
            .map_err(|err| anyhow!("failed to wait for the frame dump fence: {err:?}"))?;
        let path = std::env::var_os("TEAL_FRAME_DUMP")
            .map(PathBuf::from)
            .context("TEAL_FRAME_DUMP vanished")?;
        // SAFETY: the buffer is host visible and `size` bytes were allocated.
        let ptr = unsafe {
            self.device
                .map_memory(buffer.memory, 0, buffer.size, vk::MemoryMapFlags::empty())
        }
        .map_err(|err| anyhow!("failed to map the frame dump buffer: {err:?}"))?;
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, buffer.size as usize) };
        let result = write_ppm(
            &path,
            bytes,
            self.extent.width,
            self.extent.height,
            self.surface_format.format,
        );
        // SAFETY: the mapping was created above and is not used afterwards.
        unsafe { self.device.unmap_memory(buffer.memory) };
        let (colors, non_background) = ppm_stats(bytes, self.surface_format.format);
        result?;
        eprintln!(
            "teal: wrote frame dump {} ({}x{}, {} distinct colors, {} non-background pixels)",
            path.display(),
            self.extent.width,
            self.extent.height,
            colors,
            non_background
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_frame(
        &self,
        command_buffer: vk::CommandBuffer,
        slot: usize,
        image_index: usize,
        frame: &TextFrame,
        plans: &[PanePlan],
        image_draws: &[ImageDraws],
        pane_trails: &[Option<TrailQuad>],
        hopping_trail: Option<&TrailQuad>,
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
        opacity: f32,
        bands: &[CellBand],
        bg_base: u32,
        dump: Option<&OwnedBuffer>,
    ) -> Result<()> {
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the command buffer is not pending and the pool allows
        // individual resets.
        unsafe {
            self.device
                .reset_command_buffer(command_buffer, vk::CommandBufferResetFlags::empty())
        }
        .map_err(|err| anyhow!("failed to reset the Vulkan command buffer: {err:?}"))?;
        // SAFETY: `begin_info` borrows no external data and the command buffer
        // is in the initial state after reset.
        unsafe {
            self.device
                .begin_command_buffer(command_buffer, &begin_info)
        }
        .map_err(|err| anyhow!("failed to begin the Vulkan command buffer: {err:?}"))?;

        let clear = clear_color(
            self.surface_format.format,
            clear_rgb,
            opacity,
            self.composite_alpha
                .contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED),
        );
        self.begin_render_pass(
            command_buffer,
            self.render_pass,
            self.framebuffers[image_index],
            self.extent,
            Some(clear),
        );
        self.set_viewport(command_buffer, self.extent);
        self.set_full_scissor(command_buffer);

        if let Some(instances) = &self.slots[slot].instances {
            // SAFETY: the slot fence was waited before this frame was
            // recorded, so the buffer is not in use by an earlier submission.
            unsafe {
                self.device
                    .cmd_bind_vertex_buffers(command_buffer, 0, &[instances.buffer], &[0]);
            }
        }

        // The DX12 backend clears the tab bar and pane rectangles with
        // ClearRenderTargetView. vkCmdClearAttachments is the direct analogue
        // and keeps the same premultiplied clear semantics. The image and trail
        // hooks mirror the DX12 layer order.
        if let Some(bar) = tab_bar {
            self.clear_rect(command_buffer, bar.rect, bar.inactive, opacity);
            if let Some(active) = bar.tabs.get(bar.active) {
                self.clear_rect(command_buffer, *active, bar.active_color, opacity);
            }
        }

        for (plan_index, plan) in plans.iter().enumerate() {
            if plan.composite.is_some() {
                self.draw_composited_pane(
                    command_buffer,
                    image_index,
                    frame,
                    plan,
                    plan_index,
                    image_draws,
                    pane_trails,
                    bands,
                    bg_base,
                    clear,
                )?;
                continue;
            }

            if let Some((rgb, tint_opacity)) = plan.tint {
                self.clear_rect(command_buffer, plan.pane_rect, rgb, tint_opacity);
            }
            self.record_pane_content(
                command_buffer,
                frame,
                plan,
                plan_index,
                image_draws,
                pane_trails,
                bands,
                bg_base,
            )?;

            if let Some(color) = plan.dim {
                self.set_scissor(command_buffer, plan.pane_rect);
                let push = PushConstants {
                    position_scale: self.position_scale(),
                    atlas_mode: 3,
                    overlay_rgba: u32::from_le_bytes(color),
                    draw_origin: [0.0, 0.0],
                    draw_scale: 1.0,
                    padding_extend: 0,
                    cell_size: [0.0, 0.0],
                    grid_size: [0, 0],
                    scroll_offset: 0,
                    use_linear: 0,
                    srgb_target: self.srgb_target(),
                    cell_origin_y: 0,
                };
                self.bind_pipeline(command_buffer, self.solid_pipeline, self.dummy_set(), &push);
                // SAFETY: mode 3 ignores the instance data.
                unsafe {
                    self.device.cmd_draw(command_buffer, 6, 1, 0, 0);
                }
            }
        }

        // A terminal-hopping trail crosses pane boundaries, so it is drawn on
        // top of every pane, like the DX12 max-z layer.
        if let Some(quad) = hopping_trail {
            let surface = SurfaceRect {
                x: 0,
                y: 0,
                width: self.extent.width,
                height: self.extent.height,
            };
            self.draw_trail(command_buffer, quad, surface);
        }

        // SAFETY: the render pass was begun above and no second subpass is
        // recorded.
        unsafe { self.device.cmd_end_render_pass(command_buffer) };

        if let Some(dump) = dump {
            let subresource = color_subresource();
            let to_transfer = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.swapchain_images[image_index])
                .subresource_range(subresource)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
            // SAFETY: the render pass just wrote the image and the barrier
            // publishes those writes to the transfer stage.
            unsafe {
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_transfer],
                )
            };
            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .mip_level(0)
                        .base_array_layer(0)
                        .layer_count(1),
                )
                .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .image_extent(vk::Extent3D {
                    width: self.extent.width,
                    height: self.extent.height,
                    depth: 1,
                });
            // SAFETY: the buffer is large enough for the whole image and the
            // image is in TRANSFER_SRC_OPTIMAL.
            unsafe {
                self.device.cmd_copy_image_to_buffer(
                    command_buffer,
                    self.swapchain_images[image_index],
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dump.buffer,
                    &[region],
                )
            };
            let to_present = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.swapchain_images[image_index])
                .subresource_range(subresource)
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .dst_access_mask(vk::AccessFlags::empty());
            // SAFETY: the copy above read the image; this barrier restores the
            // present layout before the present operation.
            unsafe {
                self.device.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_present],
                )
            };
        }

        // SAFETY: every recorded operation above targets valid objects owned
        // by this renderer.
        unsafe { self.device.end_command_buffer(command_buffer) }
            .map_err(|err| anyhow!("failed to end the Vulkan command buffer: {err:?}"))?;
        Ok(())
    }

    fn begin_render_pass(
        &self,
        command_buffer: vk::CommandBuffer,
        render_pass: vk::RenderPass,
        framebuffer: vk::Framebuffer,
        extent: vk::Extent2D,
        clear: Option<[f32; 4]>,
    ) {
        let render_area = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent,
        };
        let clear_values = clear.map(|color| {
            [vk::ClearValue {
                color: vk::ClearColorValue { float32: color },
            }]
        });
        let mut info = vk::RenderPassBeginInfo::default()
            .render_pass(render_pass)
            .framebuffer(framebuffer)
            .render_area(render_area);
        if let Some(values) = &clear_values {
            info = info.clear_values(values);
        }
        // SAFETY: the framebuffer matches the render pass, the render area is
        // inside both, and the clear values match the attachment count.
        unsafe {
            self.device
                .cmd_begin_render_pass(command_buffer, &info, vk::SubpassContents::INLINE)
        };
    }

    fn set_viewport(&self, command_buffer: vk::CommandBuffer, extent: vk::Extent2D) {
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        // SAFETY: dynamic viewport state is declared by every bound pipeline.
        unsafe {
            self.device.cmd_set_viewport(command_buffer, 0, &[viewport]);
        }
    }

    fn set_full_scissor(&self, command_buffer: vk::CommandBuffer) {
        let scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: self.extent,
        };
        // SAFETY: dynamic scissor state is declared by every bound pipeline.
        unsafe {
            self.device.cmd_set_scissor(command_buffer, 0, &[scissor]);
        }
    }

    /// Record the normal contents of one pane, excluding its tint clear and
    /// direct-only dim overlay. Shared by the surface and layer paths.
    #[allow(clippy::too_many_arguments)]
    fn record_pane_content(
        &self,
        command_buffer: vk::CommandBuffer,
        frame: &TextFrame,
        plan: &PanePlan,
        plan_index: usize,
        image_draws: &[ImageDraws],
        pane_trails: &[Option<TrailQuad>],
        bands: &[CellBand],
        bg_base: u32,
    ) -> Result<()> {
        // BelowBackground images sit under the cell backgrounds.
        if let Some(draws) = image_draws.get(plan_index) {
            self.draw_images(command_buffer, draws, ImageLayer::BelowBackground);
        }

        let draw = &frame.panes[plan.pane_index];
        let band = bands.iter().position(|band| band.pane == plan.pane_index);
        if let Some(band_index) = band
            && let Some(cell) = &self.cell_texture
        {
            let cell_set = cell.texture.set;
            if let Some(padding) = plan.padding {
                // Mode 5: full-scissor padding extension. The shader samples
                // the edge cell from the cell texture band.
                self.set_scissor(command_buffer, padding.rect);
                let push = PushConstants {
                    position_scale: self.position_scale(),
                    atlas_mode: 5,
                    overlay_rgba: plan.cell_opacity.to_bits(),
                    draw_origin: plan.origin,
                    draw_scale: plan.font_scale,
                    padding_extend: u32::from(padding.extend_top)
                        | (u32::from(padding.extend_bottom) << 1),
                    cell_size: draw.cell_size,
                    grid_size: [bands[band_index].cols, u32::from(padding.viewport_rows)],
                    scroll_offset: padding.scroll_offset,
                    use_linear: 0,
                    srgb_target: self.srgb_target(),
                    cell_origin_y: bands[band_index].y,
                };
                self.bind_pipeline(command_buffer, self.opaque_pipeline, cell_set, &push);
                // SAFETY: the opaque pipeline reads the bound instance buffer;
                // the shader ignores this instance for mode 5.
                unsafe {
                    self.device
                        .cmd_draw(command_buffer, 6, 1, 0, bg_base + band_index as u32);
                }
            } else {
                // Mode 4: grid-aligned quad. The instance itself carries the
                // band's UV rectangle.
                self.set_scissor(command_buffer, plan.clip);
                let push = PushConstants {
                    position_scale: self.position_scale(),
                    atlas_mode: 4,
                    overlay_rgba: plan.cell_opacity.to_bits(),
                    draw_origin: plan.origin,
                    draw_scale: plan.font_scale,
                    padding_extend: 0,
                    cell_size: [0.0, 0.0],
                    grid_size: [0, 0],
                    scroll_offset: 0,
                    use_linear: 0,
                    srgb_target: self.srgb_target(),
                    cell_origin_y: bands[band_index].y,
                };
                self.bind_pipeline(command_buffer, self.opaque_pipeline, cell_set, &push);
                // SAFETY: the instance buffer contains one bg instance per band
                // at `bg_base + band_index`.
                unsafe {
                    self.device
                        .cmd_draw(command_buffer, 6, 1, 0, bg_base + band_index as u32);
                }
            }
        }

        self.set_scissor(command_buffer, plan.clip);
        // BelowText images sit above cell backgrounds and below glyphs.
        if let Some(draws) = image_draws.get(plan_index) {
            self.draw_images(command_buffer, draws, ImageLayer::BelowText);
        }
        self.draw_batches(command_buffer, frame, plan, Layer::Background)?;
        // The trail goes over cell backgrounds and under glyphs and the live
        // cursor (its shader masks the cursor rectangle).
        if let Some(quad) = pane_trails.get(plan_index).and_then(Option::as_ref) {
            self.draw_trail(command_buffer, quad, plan.clip);
        }
        self.draw_batches(command_buffer, frame, plan, Layer::Text)?;
        self.draw_batches(command_buffer, frame, plan, Layer::Overlay)?;
        if let Some(draws) = image_draws.get(plan_index) {
            self.draw_images(command_buffer, draws, ImageLayer::AboveText);
        }
        Ok(())
    }

    /// Draw one composited pane: save the backdrop, optionally blur it, render
    /// the pane into the isolated layer, then composite it back.
    #[allow(clippy::too_many_arguments)]
    fn draw_composited_pane(
        &self,
        command_buffer: vk::CommandBuffer,
        image_index: usize,
        frame: &TextFrame,
        plan: &PanePlan,
        plan_index: usize,
        image_draws: &[ImageDraws],
        pane_trails: &[Option<TrailQuad>],
        bands: &[CellBand],
        bg_base: u32,
        clear: [f32; 4],
    ) -> Result<()> {
        let composite = plan.composite.as_ref().expect("composited pane plan");
        let compositor = self.compositor.as_ref().expect("compositor was prepared");
        let surface = SurfaceRect {
            x: 0,
            y: 0,
            width: self.extent.width,
            height: self.extent.height,
        };
        let mask = RoundedMask {
            rect: plan.pane_rect,
            offset: [0.0; 2],
            radii: composite.radii,
            clip: None,
        };
        let visible = mask.visible_in(surface);

        // SAFETY: the frame's initial render pass was begun before the loop.
        unsafe { self.device.cmd_end_render_pass(command_buffer) };

        let passes = composite
            .blur
            .enabled()
            .then(|| BlurPasses::new(visible, surface, composite.blur.radius()));
        let crossfade = composite.replaces_clear && composite.opacity < 1.0;
        if passes.is_some() || crossfade {
            self.copy_backdrop(command_buffer, image_index, compositor);
        } else {
            transition_image(
                &self.device,
                command_buffer,
                self.swapchain_images[image_index],
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            );
        }
        if let Some(passes) = &passes {
            self.filter_backdrop(command_buffer, compositor, passes);
        } else {
            // Unused bindings still need the descriptor's declared layout.
            let prepare_unused = |image| {
                transition_image(
                    &self.device,
                    command_buffer,
                    image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_READ,
                );
            };
            prepare_unused(compositor.filtered[0].image);
            if !crossfade {
                prepare_unused(compositor.below.image);
            }
        }

        let layer_clear = plan.tint.map_or(clear, |(rgb, alpha)| {
            let premultiplied = !composite.replaces_clear
                || self
                    .composite_alpha
                    .contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED);
            clear_color(self.surface_format.format, rgb, alpha, premultiplied)
        });
        // Make the previous frame's shader read visible before clearing/writing.
        transition_image(
            &self.device,
            command_buffer,
            compositor._layer.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        );
        self.begin_render_pass(
            command_buffer,
            compositor.layer_pass,
            compositor.layer_framebuffer,
            self.extent,
            Some(layer_clear),
        );
        self.set_viewport(command_buffer, self.extent);
        self.set_full_scissor(command_buffer);
        self.record_pane_content(
            command_buffer,
            frame,
            plan,
            plan_index,
            image_draws,
            pane_trails,
            bands,
            bg_base,
        )?;
        // SAFETY: the layer render pass was begun above.
        unsafe { self.device.cmd_end_render_pass(command_buffer) };
        transition_image(
            &self.device,
            command_buffer,
            compositor._layer.image,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::SHADER_READ,
        );

        // The continuation pass preserves the already drawn backdrop.
        self.begin_render_pass(
            command_buffer,
            self.load_render_pass,
            self.framebuffers[image_index],
            self.extent,
            None,
        );
        self.set_viewport(command_buffer, self.extent);
        self.set_full_scissor(command_buffer);
        self.draw_composite(
            command_buffer,
            compositor,
            plan,
            passes.as_ref(),
            visible,
            clear,
        );
        Ok(())
    }

    /// Copy the current swapchain image into the compositor's saved backdrop.
    fn copy_backdrop(
        &self,
        command_buffer: vk::CommandBuffer,
        image_index: usize,
        compositor: &Compositor,
    ) {
        let image = self.swapchain_images[image_index];
        transition_image(
            &self.device,
            command_buffer,
            image,
            vk::ImageLayout::PRESENT_SRC_KHR,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::TRANSFER_READ,
        );
        transition_image(
            &self.device,
            command_buffer,
            compositor.below.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let region = vk::ImageCopy::default()
            .src_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .base_array_layer(0)
                    .layer_count(1),
            )
            .dst_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .base_array_layer(0)
                    .layer_count(1),
            )
            .src_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .dst_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .extent(vk::Extent3D {
                width: self.extent.width,
                height: self.extent.height,
                depth: 1,
            });
        // SAFETY: both images are 2D color targets covering the copy extent and
        // are in the layouts named here.
        unsafe {
            self.device.cmd_copy_image(
                command_buffer,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                compositor.below.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        transition_image(
            &self.device,
            command_buffer,
            compositor.below.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        transition_image(
            &self.device,
            command_buffer,
            image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::TRANSFER_READ,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        );
    }

    /// Run the downsample and two separable gaussian passes.
    fn filter_backdrop(
        &self,
        command_buffer: vk::CommandBuffer,
        compositor: &Compositor,
        passes: &BlurPasses,
    ) {
        let target_size = compositor.filtered_extent;
        let surface = SurfaceRect {
            x: 0,
            y: 0,
            width: self.extent.width,
            height: self.extent.height,
        };
        if passes.scale != 1 {
            self.record_blur_pass(
                command_buffer,
                compositor,
                0,
                compositor.below.set,
                passes.input,
                self.extent,
                surface,
                [0.0, 0.0],
                passes.scale as f32,
                &passes.kernel,
            );
        }
        let (source, source_size) = if passes.scale == 1 {
            (compositor.below.set, self.extent)
        } else {
            (compositor.filtered[0].set, target_size)
        };
        self.record_blur_pass(
            command_buffer,
            compositor,
            1,
            source,
            passes.horizontal,
            source_size,
            passes.bounds,
            [1.0, 0.0],
            0.0,
            &passes.kernel,
        );
        // The vertical pass always lands in filtered[0], the sampled binding.
        self.record_blur_pass(
            command_buffer,
            compositor,
            0,
            compositor.filtered[1].set,
            passes.output,
            target_size,
            passes.bounds,
            [0.0, 1.0],
            0.0,
            &passes.kernel,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_blur_pass(
        &self,
        command_buffer: vk::CommandBuffer,
        compositor: &Compositor,
        target: usize,
        source: vk::DescriptorSet,
        rect: SurfaceRect,
        source_size: vk::Extent2D,
        last_center: SurfaceRect,
        axis: [f32; 2],
        source_scale: f32,
        kernel: &BlurKernel,
    ) {
        let size = compositor.filtered_extent;
        // Order the previous shader read before this target is overwritten.
        transition_image(
            &self.device,
            command_buffer,
            compositor.filtered[target].image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        );
        self.begin_render_pass(
            command_buffer,
            compositor.blur_pass,
            compositor.blur_framebuffers[target],
            size,
            None,
        );
        self.set_viewport(command_buffer, size);
        self.set_scissor_to(command_buffer, rect, size);
        let push = BlurPushConstants {
            rect: [
                rect.x as f32,
                rect.y as f32,
                rect.width as f32,
                rect.height as f32,
            ],
            position_scale: [2.0 / size.width as f32, 2.0 / size.height as f32],
            inverse_source_size: [
                1.0 / source_size.width as f32,
                1.0 / source_size.height as f32,
            ],
            last_center: [
                last_center.width as f32 - 0.5,
                last_center.height as f32 - 0.5,
            ],
            axis,
            source_scale,
            center_weight: kernel.center,
            pair_count: kernel.count as f32,
            _pad: 0,
            pairs: std::array::from_fn(|index| {
                let start = index * 4;
                std::array::from_fn(|offset| kernel.pairs[start + offset])
            }),
        };
        // SAFETY: the blur pipeline uses the blur layout, descriptor set, and
        // push-constant block created for it.
        unsafe {
            self.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.blur_pipeline,
            );
            self.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.blur_pipeline_layout,
                0,
                &[source],
                &[],
            );
            let bytes = std::slice::from_raw_parts(
                &push as *const BlurPushConstants as *const u8,
                size_of::<BlurPushConstants>(),
            );
            self.device.cmd_push_constants(
                command_buffer,
                self.blur_pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                bytes,
            );
            self.device.cmd_draw(command_buffer, 6, 1, 0, 0);
            self.device.cmd_end_render_pass(command_buffer);
        }
        // Publish this pass before the next one samples it.
        transition_image(
            &self.device,
            command_buffer,
            compositor.filtered[target].image,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
    }

    fn draw_composite(
        &self,
        command_buffer: vk::CommandBuffer,
        compositor: &Compositor,
        plan: &PanePlan,
        passes: Option<&BlurPasses>,
        visible: SurfaceRect,
        window_clear: [f32; 4],
    ) {
        let composite = plan.composite.as_ref().expect("composited pane plan");
        let pipeline = if passes.is_some() || composite.replaces_clear {
            self.composite_pipeline
        } else {
            self.composite_layer_pipeline
        };
        let (strength, inverse_blur_scale, blur_last_center) =
            passes.map_or((0.0, 0.0, [0.0; 2]), |passes| {
                (
                    composite.blur.strength(),
                    1.0 / passes.scale as f32,
                    [
                        passes.bounds.width as f32 - 0.5,
                        passes.bounds.height as f32 - 0.5,
                    ],
                )
            });
        let layer_dim = composite.layer_dim.map_or([0.0; 4], |[r, g, b, alpha]| {
            clear_color(
                self.surface_format.format,
                [r, g, b],
                f32::from(alpha) / 255.0,
                true,
            )
        });
        let push = CompositePushConstants {
            rect: [
                plan.pane_rect.x as f32,
                plan.pane_rect.y as f32,
                plan.pane_rect.width as f32,
                plan.pane_rect.height as f32,
            ],
            radii: composite.radii,
            position_scale: self.position_scale(),
            strength,
            inverse_blur_scale,
            has_layer: if composite.replaces_clear { 2 } else { 1 },
            window_clear,
            border_widths: composite.border_widths,
            opacity: composite.opacity,
            blur_last_center,
            layer_dim,
            srgb_target: self.srgb_target(),
            border_rgb: [
                composite.border[0],
                composite.border[1],
                composite.border[2],
            ],
        };
        self.set_scissor(command_buffer, visible);
        // SAFETY: the composite pipelines use the composite layout, set, and
        // push-constant block created for them.
        unsafe {
            self.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            self.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.composite_pipeline_layout,
                0,
                &[compositor.composite_set],
                &[],
            );
            let bytes = std::slice::from_raw_parts(
                &push as *const CompositePushConstants as *const u8,
                size_of::<CompositePushConstants>(),
            );
            self.device.cmd_push_constants(
                command_buffer,
                self.composite_pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                bytes,
            );
            self.device.cmd_draw(command_buffer, 6, 1, 0, 0);
        }
    }

    fn draw_batches(
        &self,
        command_buffer: vk::CommandBuffer,
        frame: &TextFrame,
        plan: &PanePlan,
        layer: Layer,
    ) -> Result<()> {
        let range = frame.panes[plan.pane_index].batch_range.clone();
        for batch in &frame.batches[range] {
            if batch.layer != layer {
                continue;
            }
            let (pipeline, atlas_mode, descriptor) = match batch.kind {
                BatchKind::Atlas { kind, page } => {
                    let Some(texture) = self
                        .atlas_textures
                        .iter()
                        .find(|entry| entry.kind == kind && entry.page == page)
                    else {
                        continue;
                    };
                    let mode = match kind {
                        AtlasKind::Alpha => 0,
                        AtlasKind::Color => 1,
                    };
                    (self.glyph_pipeline, mode, texture.texture.set)
                }
                BatchKind::Solid => (self.solid_pipeline, 2, self.dummy_set()),
                BatchKind::OpaqueSolid => (self.opaque_pipeline, 2, self.dummy_set()),
            };
            let push = PushConstants {
                position_scale: self.position_scale(),
                atlas_mode,
                overlay_rgba: 0,
                draw_origin: plan.origin,
                draw_scale: plan.font_scale,
                padding_extend: 0,
                cell_size: [0.0, 0.0],
                grid_size: [0, 0],
                scroll_offset: 0,
                use_linear: if plan.font_scale == 1.0 { 0 } else { 1 },
                srgb_target: self.srgb_target(),
                cell_origin_y: 0,
            };
            self.bind_pipeline(command_buffer, pipeline, descriptor, &push);
            // SAFETY: the batch range and instance buffer were validated when
            // the frame was uploaded.
            unsafe {
                self.device
                    .cmd_draw(command_buffer, 6, batch.count, 0, batch.start);
            }
        }
        Ok(())
    }

    /// Draw one pane's image quads for a layer. The image pipeline owns its
    /// viewport/scissor state, mirroring `ImageDraws::draw` on DX12.
    fn draw_images(
        &self,
        command_buffer: vk::CommandBuffer,
        draws: &ImageDraws,
        layer: ImageLayer,
    ) {
        let mut scissor_set = false;
        for quad in draws.quads.iter().filter(|quad| quad.layer == layer) {
            let Some(texture) = self
                .image_textures
                .iter()
                .find(|texture| texture.generation == quad.generation && texture.uploaded)
            else {
                continue;
            };
            if let Some(clip) = quad.tile_clip {
                self.set_scissor(command_buffer, clip);
            } else if !scissor_set {
                self.set_scissor(command_buffer, draws.clip);
                scissor_set = true;
            }
            let push = ImagePushConstants {
                dst_rect: quad.dst,
                src_rect: quad.src,
                position_scale: self.position_scale(),
                texel_size: quad.texel,
                alpha: quad.alpha,
                srgb_target: self.srgb_target(),
            };
            // SAFETY: the image pipeline uses the shared pipeline layout, the
            // descriptor set points at this texture, and the push constant
            // block fits the layout's range.
            unsafe {
                self.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.image_pipeline,
                );
                self.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[texture.texture.set],
                    &[],
                );
                let bytes = std::slice::from_raw_parts(
                    &push as *const ImagePushConstants as *const u8,
                    size_of::<ImagePushConstants>(),
                );
                self.device.cmd_push_constants(
                    command_buffer,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytes,
                );
                self.device.cmd_draw(command_buffer, 6, 1, 0, 0);
            }
        }
        if draws
            .quads
            .first()
            .is_some_and(|quad| quad.tile_clip.is_some() && quad.layer == layer)
        {
            self.set_scissor(command_buffer, draws.clip);
        }
    }

    /// Draw one cursor-trail quad. The trail pipeline has no descriptors.
    fn draw_trail(
        &self,
        command_buffer: vk::CommandBuffer,
        quad: &TrailQuad,
        scissor: SurfaceRect,
    ) {
        let opacity = quad.opacity.clamp(0.0, 1.0);
        let [c0, c1, c2, c3] = quad.corners;
        let push = TrailPushConstants {
            corners01: [c0[0], c0[1], c1[0], c1[1]],
            corners23: [c2[0], c2[1], c3[0], c3[1]],
            cursor_rect: quad.cursor_rect,
            color: [
                quad.color[0] * opacity,
                quad.color[1] * opacity,
                quad.color[2] * opacity,
                opacity,
            ],
            position_scale: self.position_scale(),
            padding: [0.0, 0.0],
            srgb_target: self.srgb_target(),
            _pad: 0,
        };
        self.set_scissor(command_buffer, scissor);
        // SAFETY: the trail pipeline was created with `trail_pipeline_layout`,
        // which declares this push-constant range, and it needs no descriptor
        // set.
        unsafe {
            self.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.trail_pipeline,
            );
            let bytes = std::slice::from_raw_parts(
                &push as *const TrailPushConstants as *const u8,
                size_of::<TrailPushConstants>(),
            );
            self.device.cmd_push_constants(
                command_buffer,
                self.trail_pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                bytes,
            );
            self.device.cmd_draw(command_buffer, 6, 1, 0, 0);
        }
    }

    fn bind_pipeline(
        &self,
        command_buffer: vk::CommandBuffer,
        pipeline: vk::Pipeline,
        descriptor: vk::DescriptorSet,
        push: &PushConstants,
    ) {
        // SAFETY: pipeline and descriptor set are compatible with the layout,
        // and the push constant range covers the whole struct.
        unsafe {
            self.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            self.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[descriptor],
                &[],
            );
            let bytes = std::slice::from_raw_parts(
                push as *const PushConstants as *const u8,
                size_of::<PushConstants>(),
            );
            self.device.cmd_push_constants(
                command_buffer,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                bytes,
            );
        }
    }

    fn set_scissor(&self, command_buffer: vk::CommandBuffer, rect: crate::renderer::SurfaceRect) {
        self.set_scissor_to(command_buffer, rect, self.extent);
    }

    fn set_scissor_to(
        &self,
        command_buffer: vk::CommandBuffer,
        rect: crate::renderer::SurfaceRect,
        extent: vk::Extent2D,
    ) {
        let x0 = rect.x.min(extent.width);
        let y0 = rect.y.min(extent.height);
        let x1 = rect.x.saturating_add(rect.width).min(extent.width);
        let y1 = rect.y.saturating_add(rect.height).min(extent.height);
        let scissor = vk::Rect2D {
            offset: vk::Offset2D {
                x: x0 as i32,
                y: y0 as i32,
            },
            extent: vk::Extent2D {
                width: x1.saturating_sub(x0),
                height: y1.saturating_sub(y0),
            },
        };
        // SAFETY: dynamic scissor state is declared by every bound pipeline.
        unsafe {
            self.device.cmd_set_scissor(command_buffer, 0, &[scissor]);
        }
    }

    fn clear_rect(
        &self,
        command_buffer: vk::CommandBuffer,
        rect: crate::renderer::SurfaceRect,
        rgb: [u8; 3],
        opacity: f32,
    ) {
        let x0 = rect.x.min(self.extent.width);
        let y0 = rect.y.min(self.extent.height);
        let x1 = rect.x.saturating_add(rect.width).min(self.extent.width);
        let y1 = rect.y.saturating_add(rect.height).min(self.extent.height);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let clear = clear_color(
            self.surface_format.format,
            rgb,
            opacity,
            self.composite_alpha
                .contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED),
        );
        let attachment = vk::ClearAttachment::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .color_attachment(0)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: clear },
            });
        let clear_rect = vk::ClearRect::default()
            .rect(vk::Rect2D {
                offset: vk::Offset2D {
                    x: x0 as i32,
                    y: y0 as i32,
                },
                extent: vk::Extent2D {
                    width: x1 - x0,
                    height: y1 - y0,
                },
            })
            .base_array_layer(0)
            .layer_count(1);
        // SAFETY: the clear happens inside the active render pass and the rect
        // is clamped to the render area.
        unsafe {
            self.device
                .cmd_clear_attachments(command_buffer, &[attachment], &[clear_rect]);
        }
    }

    fn create_render_targets(&mut self) -> Result<()> {
        self.render_pass = create_render_pass(&self.device, self.surface_format.format)?;
        self.load_render_pass = create_load_render_pass(&self.device, self.surface_format.format)?;
        self.framebuffers = create_framebuffers(
            &self.device,
            self.render_pass,
            &self.image_views,
            self.extent,
        )?;
        self.pipeline_layout = create_pipeline_layout(
            &self.device,
            self.descriptor_set_layout,
            size_of::<PushConstants>() as u32,
        )?;
        self.trail_pipeline_layout = create_trail_pipeline_layout(&self.device)?;
        self.glyph_pipeline = self.create_graphics_pipeline(self.render_pass, true)?;
        self.solid_pipeline = self.create_graphics_pipeline(self.render_pass, true)?;
        self.opaque_pipeline = self.create_graphics_pipeline(self.render_pass, false)?;
        self.image_pipeline = self.create_quad_pipeline(
            IMAGE_VERTEX_SHADER,
            IMAGE_FRAGMENT_SHADER,
            self.pipeline_layout,
            true,
        )?;
        self.trail_pipeline = self.create_quad_pipeline(
            TRAIL_VERTEX_SHADER,
            TRAIL_FRAGMENT_SHADER,
            self.trail_pipeline_layout,
            true,
        )?;
        self.blur_pipeline = self.create_quad_pipeline(
            BLUR_VERTEX_SHADER,
            BLUR_FRAGMENT_SHADER,
            self.blur_pipeline_layout,
            false,
        )?;
        self.composite_pipeline = self.create_quad_pipeline(
            COMPOSITE_VERTEX_SHADER,
            COMPOSITE_FRAGMENT_SHADER,
            self.composite_pipeline_layout,
            false,
        )?;
        self.composite_layer_pipeline = self.create_quad_pipeline(
            COMPOSITE_VERTEX_SHADER,
            COMPOSITE_FRAGMENT_SHADER,
            self.composite_pipeline_layout,
            true,
        )?;
        Ok(())
    }

    fn create_graphics_pipeline(
        &self,
        render_pass: vk::RenderPass,
        blend_enabled: bool,
    ) -> Result<vk::Pipeline> {
        // SAFETY: the embedded SPIR-V was produced from the checked-in GLSL by
        // glslang and validated with spirv-val.
        let vertex_code = load_spirv(VERTEX_SHADER)?;
        let fragment_code = load_spirv(FRAGMENT_SHADER)?;
        let vertex_module = create_shader_module(&self.device, &vertex_code)?;
        let fragment_module = match create_shader_module(&self.device, &fragment_code) {
            Ok(module) => module,
            Err(err) => {
                // SAFETY: the vertex module is no longer used after this error.
                unsafe { self.device.destroy_shader_module(vertex_module, None) };
                return Err(err);
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vertex_module)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fragment_module)
                .name(c"main"),
        ];
        let binding = vk::VertexInputBindingDescription::default()
            .binding(0)
            .stride(size_of::<Instance>() as u32)
            .input_rate(vk::VertexInputRate::INSTANCE);
        let attributes = [
            vk::VertexInputAttributeDescription::default()
                .location(0)
                .binding(0)
                .format(vk::Format::R32G32_SFLOAT)
                .offset(std::mem::offset_of!(Instance, position) as u32),
            vk::VertexInputAttributeDescription::default()
                .location(1)
                .binding(0)
                .format(vk::Format::R32G32_SFLOAT)
                .offset(std::mem::offset_of!(Instance, size) as u32),
            vk::VertexInputAttributeDescription::default()
                .location(2)
                .binding(0)
                .format(vk::Format::R32G32B32A32_SFLOAT)
                .offset(std::mem::offset_of!(Instance, uv) as u32),
            vk::VertexInputAttributeDescription::default()
                .location(3)
                .binding(0)
                .format(vk::Format::R8G8B8A8_UNORM)
                .offset(std::mem::offset_of!(Instance, color) as u32),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(std::slice::from_ref(&binding))
            .vertex_attribute_descriptions(&attributes);
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment = vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(blend_enabled)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
            .attachments(std::slice::from_ref(&blend_attachment));
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let pipeline_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(self.pipeline_layout)
            .render_pass(render_pass)
            .subpass(0);
        // SAFETY: all create-info pointers borrow locals that outlive this
        // call and the render pass/layout belong to this device.
        let pipelines = unsafe {
            self.device
                .create_graphics_pipelines(vk::PipelineCache::null(), &[pipeline_info], None)
        };
        // SAFETY: the shader modules are no longer needed once the pipeline is
        // created (or creation failed).
        unsafe {
            self.device.destroy_shader_module(vertex_module, None);
            self.device.destroy_shader_module(fragment_module, None);
        }
        pipelines
            .map_err(|(_, err)| anyhow!("failed to create the Vulkan text pipeline: {err:?}"))
            .map(|pipelines| pipelines[0])
    }

    /// Create a full-surface quad pipeline from a vertex/fragment pair. Used by
    /// the image and cursor-trail passes, which generate six vertices and carry
    /// everything else in push constants.
    fn create_quad_pipeline(
        &self,
        vertex_bytes: &[u8],
        fragment_bytes: &[u8],
        layout: vk::PipelineLayout,
        blend_enabled: bool,
    ) -> Result<vk::Pipeline> {
        // SAFETY: the embedded SPIR-V was produced from the checked-in GLSL by
        // glslang and validated with spirv-val.
        let vertex_code = load_spirv(vertex_bytes)?;
        let fragment_code = load_spirv(fragment_bytes)?;
        let vertex_module = create_shader_module(&self.device, &vertex_code)?;
        let fragment_module = match create_shader_module(&self.device, &fragment_code) {
            Ok(module) => module,
            Err(err) => {
                // SAFETY: the vertex module is no longer used after this error.
                unsafe { self.device.destroy_shader_module(vertex_module, None) };
                return Err(err);
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vertex_module)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fragment_module)
                .name(c"main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        // Both passes output premultiplied color, matching DX12's
        // ONE / INV_SRC_ALPHA blend.
        let blend_attachment = vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(blend_enabled)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
            .attachments(std::slice::from_ref(&blend_attachment));
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let pipeline_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(self.render_pass)
            .subpass(0);
        // SAFETY: all create-info pointers borrow locals that outlive this
        // call and the render pass/layout belong to this device.
        let pipelines = unsafe {
            self.device
                .create_graphics_pipelines(vk::PipelineCache::null(), &[pipeline_info], None)
        };
        // SAFETY: the shader modules are no longer needed once the pipeline is
        // created (or creation failed).
        unsafe {
            self.device.destroy_shader_module(vertex_module, None);
            self.device.destroy_shader_module(fragment_module, None);
        }
        pipelines
            .map_err(|(_, err)| anyhow!("failed to create a Vulkan quad pipeline: {err:?}"))
            .map(|pipelines| pipelines[0])
    }

    fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Result<Texture> {
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: width.max(1),
                height: height.max(1),
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: create info has no borrowed pointers and the handles belong
        // to this device.
        let image = unsafe { self.device.create_image(&image_info, None) }
            .map_err(|err| anyhow!("failed to create a Vulkan texture: {err:?}"))?;
        // SAFETY: `image` was just created by this device.
        let requirements = unsafe { self.device.get_image_memory_requirements(image) };
        let memory_type = memory_type_index(
            &self.instance,
            self.physical_device,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: the requirements came from this image and the type index is
        // valid for this physical device.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(err) => {
                // SAFETY: no memory was allocated and the image is not used.
                unsafe { self.device.destroy_image(image, None) };
                return Err(anyhow!("failed to allocate Vulkan texture memory: {err:?}"));
            }
        };
        // SAFETY: the memory is large enough for the image's requirements.
        if let Err(err) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: both handles are valid and not used after this error.
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(anyhow!("failed to bind Vulkan texture memory: {err:?}"));
        }
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .components(vk::ComponentMapping::default())
            .subresource_range(color_subresource());
        // SAFETY: the image is a 2D color texture with one mip/layer.
        let view = match unsafe { self.device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(err) => {
                // SAFETY: no view was created; the image and memory are unused.
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(anyhow!("failed to create a Vulkan texture view: {err:?}"));
            }
        };
        let set = match self.allocate_descriptor_set(view) {
            Ok(set) => set,
            Err(err) => {
                // SAFETY: the view was just created and nothing else uses it.
                unsafe {
                    self.device.destroy_image_view(view, None);
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(err);
            }
        };
        Ok(Texture {
            device: self.device.clone(),
            pool: self.descriptor_pool,
            image,
            view,
            memory,
            set,
            layout: vk::ImageLayout::UNDEFINED,
        })
    }

    fn prepare_compositor(&mut self, needed: bool, blur_scale: Option<u32>) -> Result<()> {
        if !needed {
            return Ok(());
        }
        let extent = self.extent;
        let scale = blur_scale.unwrap_or(4);
        if let Some(compositor) = &self.compositor
            && compositor.surface.width >= extent.width
            && compositor.surface.height >= extent.height
            && compositor.filtered_scale <= scale
        {
            return Ok(());
        }
        // SAFETY: no in-flight submission may still use the old compositor
        // textures and framebuffers when they are replaced.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
        self.compositor = None;
        self.compositor = Some(self.create_compositor(extent, scale)?);
        Ok(())
    }

    fn create_compositor(&self, extent: vk::Extent2D, scale: u32) -> Result<Compositor> {
        let format = self.surface_format.format;
        let filtered_extent = vk::Extent2D {
            width: extent.width.div_ceil(scale).max(1),
            height: extent.height.div_ceil(scale).max(1),
        };
        let below = self.create_texture(
            extent.width,
            extent.height,
            format,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        let render_target = vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        let filtered = [
            self.create_texture(
                filtered_extent.width,
                filtered_extent.height,
                format,
                render_target,
            )?,
            self.create_texture(
                filtered_extent.width,
                filtered_extent.height,
                format,
                render_target,
            )?,
        ];
        let layer = self.create_texture(extent.width, extent.height, format, render_target)?;
        let layer_pass = create_compositor_render_pass(
            &self.device,
            format,
            vk::AttachmentLoadOp::CLEAR,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        )?;
        let blur_pass = create_compositor_render_pass(
            &self.device,
            format,
            vk::AttachmentLoadOp::DONT_CARE,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        )?;
        let layer_framebuffer =
            create_framebuffers(&self.device, layer_pass, &[layer.view], extent)?
                .pop()
                .context("missing layer framebuffer")?;
        let blur_framebuffers: [vk::Framebuffer; 2] = create_framebuffers(
            &self.device,
            blur_pass,
            &[filtered[0].view, filtered[1].view],
            filtered_extent,
        )?
        .try_into()
        .map_err(|_| anyhow!("missing blur framebuffers"))?;
        let composite_set = self.allocate_composite_set()?;
        self.write_composite_set(composite_set, &below, &layer, &filtered[0]);
        Ok(Compositor {
            device: self.device.clone(),
            pool: self.descriptor_pool,
            below,
            filtered,
            _layer: layer,
            layer_pass,
            blur_pass,
            layer_framebuffer,
            blur_framebuffers,
            composite_set,
            surface: extent,
            filtered_extent,
            filtered_scale: scale,
        })
    }

    fn allocate_composite_set(&self) -> Result<vk::DescriptorSet> {
        let layouts = [self.composite_set_layout];
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.descriptor_pool)
            .set_layouts(&layouts);
        // SAFETY: the pool has capacity and the layout comes from this device.
        let sets = unsafe { self.device.allocate_descriptor_sets(&info) }
            .map_err(|err| anyhow!("failed to allocate a compositor descriptor set: {err:?}"))?;
        Ok(sets[0])
    }

    fn write_composite_set(
        &self,
        set: vk::DescriptorSet,
        below: &Texture,
        layer: &Texture,
        filtered: &Texture,
    ) {
        let image_info = |view| {
            vk::DescriptorImageInfo::default()
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image_view(view)
                .sampler(self.linear_sampler)
        };
        let images = [
            image_info(below.view),
            image_info(layer.view),
            image_info(filtered.view),
        ];
        let writes: [vk::WriteDescriptorSet; 3] = std::array::from_fn(|index| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(index as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&images[index]))
        });
        // SAFETY: the set was allocated with these three bindings and the image
        // infos outlive this call.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    fn allocate_descriptor_set(&self, view: vk::ImageView) -> Result<vk::DescriptorSet> {
        let layouts = [self.descriptor_set_layout];
        let info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.descriptor_pool)
            .set_layouts(&layouts);
        // SAFETY: the pool has capacity for another set and the layout comes
        // from this device.
        let sets = unsafe { self.device.allocate_descriptor_sets(&info) }
            .map_err(|err| anyhow!("failed to allocate a Vulkan descriptor set: {err:?}"))?;
        let set = sets[0];
        let nearest = vk::DescriptorImageInfo::default()
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image_view(view)
            .sampler(self.nearest_sampler);
        let linear = vk::DescriptorImageInfo::default()
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image_view(view)
            .sampler(self.linear_sampler);
        let image_infos = [nearest, linear];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&image_infos[0])),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&image_infos[1])),
        ];
        // SAFETY: the descriptor set was just allocated and the image infos
        // outlive this call.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        Ok(set)
    }

    fn create_host_buffer(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<OwnedBuffer> {
        let buffer_info = vk::BufferCreateInfo::default()
            .size(size.max(1))
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: the create info has no borrowed pointers.
        let buffer = unsafe { self.device.create_buffer(&buffer_info, None) }
            .map_err(|err| anyhow!("failed to create a Vulkan staging buffer: {err:?}"))?;
        // SAFETY: the buffer was just created by this device.
        let requirements = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let memory_type = match memory_type_index(
            &self.instance,
            self.physical_device,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::empty(),
        ) {
            Ok(index) => index,
            Err(err) => {
                // SAFETY: the buffer was just created and nothing uses it.
                unsafe { self.device.destroy_buffer(buffer, None) };
                return Err(err);
            }
        };
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: the allocation size/type come from this buffer.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(err) => {
                // SAFETY: no memory was allocated.
                unsafe { self.device.destroy_buffer(buffer, None) };
                return Err(anyhow!("failed to allocate Vulkan staging memory: {err:?}"));
            }
        };
        // SAFETY: the allocation satisfies this buffer's requirements.
        if let Err(err) = unsafe { self.device.bind_buffer_memory(buffer, memory, 0) } {
            // SAFETY: both handles are valid and not used after this error.
            unsafe {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
            }
            return Err(anyhow!("failed to bind Vulkan staging memory: {err:?}"));
        }
        Ok(OwnedBuffer {
            device: self.device.clone(),
            buffer,
            memory,
            size: size.max(1),
        })
    }

    fn create_dummy_texture(&mut self) -> Result<()> {
        let mut texture = self.create_texture(
            1,
            1,
            vk::Format::R8_UNORM,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        self.upload_texture_now(&mut texture, 1, 1, &[255u8])?;
        self.dummy_texture = Some(texture);
        Ok(())
    }

    fn upload_texture_now(
        &self,
        texture: &mut Texture,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<()> {
        let staging =
            self.create_host_buffer(data.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        // SAFETY: the staging buffer is host visible and large enough.
        let ptr = unsafe {
            self.device
                .map_memory(staging.memory, 0, staging.size, vk::MemoryMapFlags::empty())
        }
        .map_err(|err| anyhow!("failed to map a staging buffer: {err:?}"))?;
        // SAFETY: the destination was mapped above and has `data.len()` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
            self.device.unmap_memory(staging.memory);
        }
        self.record_upload_commands(texture, &staging, width, height, vk::Format::R8_UNORM)
    }

    fn record_upload_commands(
        &self,
        texture: &mut Texture,
        staging: &OwnedBuffer,
        width: u32,
        height: u32,
        _format: vk::Format,
    ) -> Result<()> {
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the dedicated upload command buffer is not pending.
        unsafe {
            self.device.reset_command_buffer(
                self.upload_command_buffer,
                vk::CommandBufferResetFlags::empty(),
            )
        }
        .map_err(|err| anyhow!("failed to reset the upload command buffer: {err:?}"))?;
        // SAFETY: the command buffer is in the initial state after reset.
        unsafe {
            self.device
                .begin_command_buffer(self.upload_command_buffer, &begin_info)
        }
        .map_err(|err| anyhow!("failed to begin the upload command buffer: {err:?}"))?;
        transition_image(
            &self.device,
            self.upload_command_buffer,
            texture.image,
            texture.layout,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        copy_buffer_to_image_region(
            &self.device,
            self.upload_command_buffer,
            staging.buffer,
            0,
            texture.image,
            0,
            0,
            width,
            height,
        );
        transition_image(
            &self.device,
            self.upload_command_buffer,
            texture.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        // SAFETY: all recorded work targets valid handles.
        unsafe { self.device.end_command_buffer(self.upload_command_buffer) }
            .map_err(|err| anyhow!("failed to end the upload command buffer: {err:?}"))?;
        let command_buffers = [self.upload_command_buffer];
        let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
        // SAFETY: the upload command buffer was recorded for this queue family
        // and `upload_fence` is not in use.
        unsafe {
            self.device
                .reset_fences(&[self.upload_fence])
                .map_err(|err| anyhow!("failed to reset the upload fence: {err:?}"))?;
            self.device
                .queue_submit(self.queue, &[submit], self.upload_fence)
                .map_err(|err| anyhow!("failed to submit the texture upload: {err:?}"))?;
            self.device
                .wait_for_fences(&[self.upload_fence], true, u64::MAX)
                .map_err(|err| anyhow!("failed to wait for the texture upload: {err:?}"))?;
        }
        texture.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        Ok(())
    }

    fn upload_textures(
        &mut self,
        cache: &GlyphCache,
        frame: &TextFrame,
        bands: &[CellBand],
        image_sources: &HashMap<u64, &ImagePixels>,
    ) -> Result<()> {
        let mut jobs: Vec<AtlasUploadJob> = Vec::new();
        for &(kind, page, dirty) in &frame.pending_uploads {
            jobs.push(AtlasUploadJob {
                kind,
                page,
                dirty: Some(dirty),
            });
        }
        for batch in &frame.batches {
            if let BatchKind::Atlas { kind, page } = batch.kind
                && !jobs.iter().any(|job| job.kind == kind && job.page == page)
            {
                jobs.push(AtlasUploadJob {
                    kind,
                    page,
                    dirty: None,
                });
            }
        }

        // Create textures for referenced pages before recording anything, so
        // no mutable borrow of the atlas list overlaps command recording.
        for job in &jobs {
            if self
                .atlas_textures
                .iter()
                .any(|entry| entry.kind == job.kind && entry.page == job.page)
            {
                continue;
            }
            let format = match job.kind {
                AtlasKind::Alpha => vk::Format::R8_UNORM,
                AtlasKind::Color => vk::Format::R8G8B8A8_SRGB,
            };
            let texture = self.create_texture(
                PAGE_SIZE,
                PAGE_SIZE,
                format,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            )?;
            self.atlas_textures.push(AtlasTexture {
                kind: job.kind,
                page: job.page,
                texture,
            });
        }

        let needs_cell_upload = !bands.is_empty();
        let needs_image_upload = self.image_textures.iter().any(|image| !image.uploaded);
        let needs_atlas_upload = jobs.iter().any(|job| {
            job.dirty.is_some()
                || self
                    .atlas_textures
                    .iter()
                    .find(|entry| entry.kind == job.kind && entry.page == job.page)
                    .is_some_and(|entry| entry.texture.layout == vk::ImageLayout::UNDEFINED)
        });
        if !needs_cell_upload && !needs_image_upload && !needs_atlas_upload {
            return Ok(());
        }

        // SAFETY: the upload command buffer is not pending at this point.
        unsafe {
            self.device.reset_command_buffer(
                self.upload_command_buffer,
                vk::CommandBufferResetFlags::empty(),
            )
        }
        .map_err(|err| anyhow!("failed to reset the upload command buffer: {err:?}"))?;
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the command buffer is in the initial state after reset.
        unsafe {
            self.device
                .begin_command_buffer(self.upload_command_buffer, &begin_info)
        }
        .map_err(|err| anyhow!("failed to begin the upload command buffer: {err:?}"))?;

        let mut staging_buffers: Vec<OwnedBuffer> = Vec::new();

        for job in &jobs {
            let Some(index) = self
                .atlas_textures
                .iter()
                .position(|entry| entry.kind == job.kind && entry.page == job.page)
            else {
                continue;
            };
            if job.dirty.is_none()
                && self.atlas_textures[index].texture.layout
                    == vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            {
                continue;
            }
            let page = match job.kind {
                AtlasKind::Alpha => cache
                    .atlas()
                    .alpha()
                    .pages()
                    .get(job.page as usize)
                    .context("missing alpha atlas page")?,
                AtlasKind::Color => cache
                    .atlas()
                    .color()
                    .pages()
                    .get(job.page as usize)
                    .context("missing color atlas page")?,
            };
            let region = if self.atlas_textures[index].texture.layout == vk::ImageLayout::UNDEFINED
            {
                DirtyRegion {
                    x: 0,
                    y: 0,
                    width: PAGE_SIZE,
                    height: PAGE_SIZE,
                }
            } else {
                job.dirty.unwrap_or(DirtyRegion {
                    x: 0,
                    y: 0,
                    width: PAGE_SIZE,
                    height: PAGE_SIZE,
                })
            };
            let bpp = job.kind.bytes_per_pixel();
            let row_bytes = region.width as usize * bpp;
            let mut data = vec![0u8; row_bytes * region.height as usize];
            let pixels = page.pixels();
            for row in 0..region.height as usize {
                let src_start =
                    ((row + region.y as usize) * PAGE_SIZE as usize + region.x as usize) * bpp;
                let dst_start = row * row_bytes;
                data[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&pixels[src_start..src_start + row_bytes]);
            }
            let staging =
                self.create_host_buffer(data.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            // SAFETY: the staging buffer is host visible and exactly the data
            // length was allocated.
            let ptr = unsafe {
                self.device
                    .map_memory(staging.memory, 0, staging.size, vk::MemoryMapFlags::empty())
            }
            .map_err(|err| anyhow!("failed to map an atlas staging buffer: {err:?}"))?;
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
                self.device.unmap_memory(staging.memory);
            }

            let image = self.atlas_textures[index].texture.image;
            let old_layout = self.atlas_textures[index].texture.layout;
            let (src_stage, src_access) = if old_layout == vk::ImageLayout::UNDEFINED {
                (
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::AccessFlags::empty(),
                )
            } else {
                (
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::AccessFlags::SHADER_READ,
                )
            };
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                src_stage,
                vk::PipelineStageFlags::TRANSFER,
                src_access,
                vk::AccessFlags::TRANSFER_WRITE,
            );
            copy_buffer_to_image_region(
                &self.device,
                self.upload_command_buffer,
                staging.buffer,
                0,
                image,
                region.x,
                region.y,
                region.width,
                region.height,
            );
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            );
            self.atlas_textures[index].texture.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
            staging_buffers.push(staging);
        }

        if let Some(cell) = &self.cell_texture
            && !bands.is_empty()
        {
            let mut data = Vec::new();
            let mut offsets = Vec::with_capacity(bands.len());
            for band in bands {
                let cells = &frame.frame_bgs[band.bg_index];
                let expected = band.cols as usize * band.rows as usize;
                debug_assert_eq!(cells.len(), expected);
                let start = data.len();
                for cell in cells.iter().take(expected) {
                    data.extend_from_slice(cell);
                }
                offsets.push((start, band.cols, band.rows, band.y));
            }
            let staging =
                self.create_host_buffer(data.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            // SAFETY: the staging buffer is host visible and large enough.
            let ptr = unsafe {
                self.device
                    .map_memory(staging.memory, 0, staging.size, vk::MemoryMapFlags::empty())
            }
            .map_err(|err| anyhow!("failed to map the cell staging buffer: {err:?}"))?;
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
                self.device.unmap_memory(staging.memory);
            }

            let image = cell.texture.image;
            let (src_stage, src_access) = if cell.texture.layout == vk::ImageLayout::UNDEFINED {
                (
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::AccessFlags::empty(),
                )
            } else {
                (
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::AccessFlags::SHADER_READ,
                )
            };
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                cell.texture.layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                src_stage,
                vk::PipelineStageFlags::TRANSFER,
                src_access,
                vk::AccessFlags::TRANSFER_WRITE,
            );
            for (offset, cols, rows, y) in offsets {
                copy_buffer_to_image_region(
                    &self.device,
                    self.upload_command_buffer,
                    staging.buffer,
                    offset as u64,
                    image,
                    0,
                    y,
                    cols,
                    rows,
                );
            }
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            );
            staging_buffers.push(staging);
        }

        for index in 0..self.image_textures.len() {
            if self.image_textures[index].uploaded {
                continue;
            }
            let generation = self.image_textures[index].generation;
            let Some(pixels) = image_sources.get(&generation) else {
                continue;
            };
            let channels = match pixels.format {
                Format::Rgba => 4,
                Format::Rgb => 3,
                Format::GrayAlpha => 2,
                Format::Gray => 1,
                Format::Png => bail!("expected decoded terminal image pixels"),
            };
            ensure!(
                pixels.width != 0
                    && pixels.height != 0
                    && pixels.data.len()
                        == pixels.width as usize * pixels.height as usize * channels,
                "invalid terminal image dimensions or pixel length",
            );
            let rgba: Cow<'_, [u8]> = if pixels.format == Format::Rgba {
                Cow::Borrowed(&pixels.data)
            } else {
                Cow::Owned(rgba_from_format(pixels.format, &pixels.data))
            };
            let mut data = Vec::with_capacity(rgba.len());
            // Filter already-premultiplied pixels so transparent texels do not
            // introduce color fringes in resized images. This mirrors DX12.
            for &[red, green, blue, alpha] in rgba.as_chunks::<4>().0 {
                let premultiply =
                    |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
                data.extend_from_slice(&[
                    premultiply(red),
                    premultiply(green),
                    premultiply(blue),
                    alpha,
                ]);
            }
            let staging =
                self.create_host_buffer(data.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            // SAFETY: the staging buffer is host visible and large enough.
            let ptr = unsafe {
                self.device
                    .map_memory(staging.memory, 0, staging.size, vk::MemoryMapFlags::empty())
            }
            .map_err(|err| anyhow!("failed to map an image staging buffer: {err:?}"))?;
            // SAFETY: the destination was mapped above and has `data.len()`
            // bytes; the mapping is released immediately after the copy.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
                self.device.unmap_memory(staging.memory);
            }

            let image = self.image_textures[index].texture.image;
            let old_layout = self.image_textures[index].texture.layout;
            let (src_stage, src_access) = if old_layout == vk::ImageLayout::UNDEFINED {
                (
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::AccessFlags::empty(),
                )
            } else {
                (
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::AccessFlags::SHADER_READ,
                )
            };
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                src_stage,
                vk::PipelineStageFlags::TRANSFER,
                src_access,
                vk::AccessFlags::TRANSFER_WRITE,
            );
            copy_buffer_to_image_region(
                &self.device,
                self.upload_command_buffer,
                staging.buffer,
                0,
                image,
                0,
                0,
                pixels.width,
                pixels.height,
            );
            transition_image(
                &self.device,
                self.upload_command_buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            );
            staging_buffers.push(staging);
        }

        // SAFETY: all recorded operations target valid objects owned by this
        // renderer.
        unsafe { self.device.end_command_buffer(self.upload_command_buffer) }
            .map_err(|err| anyhow!("failed to end the upload command buffer: {err:?}"))?;
        let command_buffers = [self.upload_command_buffer];
        let submit = vk::SubmitInfo::default().command_buffers(&command_buffers);
        // SAFETY: the command buffer was recorded for this queue family and
        // the upload fence serializes reuse.
        unsafe {
            self.device
                .reset_fences(&[self.upload_fence])
                .map_err(|err| anyhow!("failed to reset the upload fence: {err:?}"))?;
            self.device
                .queue_submit(self.queue, &[submit], self.upload_fence)
                .map_err(|err| anyhow!("failed to submit texture uploads: {err:?}"))?;
            self.device
                .wait_for_fences(&[self.upload_fence], true, u64::MAX)
                .map_err(|err| anyhow!("failed to wait for texture uploads: {err:?}"))?;
        }
        if let Some(cell) = &mut self.cell_texture {
            cell.texture.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        }
        // Only cache the new image textures after the queue has consumed their
        // copies, mirroring DX12's post-submit residency update.
        for texture in &mut self.image_textures {
            texture.texture.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
            texture.uploaded = true;
        }
        drop(staging_buffers);
        Ok(())
    }

    fn upload_instances(
        &mut self,
        slot: usize,
        frame: &TextFrame,
        bg_instances: &[Instance],
    ) -> Result<()> {
        // The slot fence was waited for this frame, so a slot that already
        // holds this identity needs no rewrite.
        if self.slots[slot].instance_identity == Some(frame.identity) {
            return Ok(());
        }
        let total = frame.instances.len() + bg_instances.len();
        let bytes = total * size_of::<Instance>();
        if self.slots[slot].instances.is_none() || self.slots[slot].instance_capacity < bytes {
            let capacity = bytes.next_power_of_two().max(4096);
            let buffer =
                self.create_host_buffer(capacity as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
            self.slots[slot].instances = Some(buffer);
            self.slots[slot].instance_capacity = capacity;
            // A reallocation retires the old contents for every slot, matching
            // the DX12 shared-buffer growth rule.
            for slot in &mut self.slots {
                slot.instance_identity = None;
            }
        }
        if total == 0 {
            self.slots[slot].instance_identity = Some(frame.identity);
            return Ok(());
        }
        let buffer = self.slots[slot]
            .instances
            .as_ref()
            .context("instance buffer is missing")?;
        // SAFETY: the slot fence was waited at the start of the frame and the
        // buffer was allocated with at least `capacity` bytes.
        let ptr = unsafe {
            self.device
                .map_memory(buffer.memory, 0, buffer.size, vk::MemoryMapFlags::empty())
        }
        .map_err(|err| anyhow!("failed to map the instance buffer: {err:?}"))?;
        unsafe {
            let mut cursor = ptr as *mut u8;
            std::ptr::copy_nonoverlapping(
                frame.instances.as_ptr() as *const u8,
                cursor,
                frame.instances.len() * size_of::<Instance>(),
            );
            cursor = cursor.add(frame.instances.len() * size_of::<Instance>());
            std::ptr::copy_nonoverlapping(
                bg_instances.as_ptr() as *const u8,
                cursor,
                std::mem::size_of_val(bg_instances),
            );
            self.device.unmap_memory(buffer.memory);
        }
        self.slots[slot].instance_identity = Some(frame.identity);
        Ok(())
    }

    fn position_scale(&self) -> [f32; 2] {
        [
            2.0 / self.extent.width.max(1) as f32,
            2.0 / self.extent.height.max(1) as f32,
        ]
    }

    fn srgb_target(&self) -> u32 {
        u32::from(format_is_srgb(self.surface_format.format))
    }

    fn dummy_set(&self) -> vk::DescriptorSet {
        self.dummy_texture
            .as_ref()
            .expect("dummy texture is initialized")
            .set
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        // SAFETY: waiting the device idle makes every queue operation that may
        // reference the swapchain images or render targets complete before
        // destruction.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
        self.compositor = None;
        self.destroy_render_targets();
        self.destroy_swapchain_resources();

        let resources = match create_swapchain_resources(
            &self.surface_fn,
            &self.swapchain_fn,
            &self.device,
            self.physical_device,
            self.surface,
            vk::Extent2D {
                width: self.requested_width.max(1),
                height: self.requested_height.max(1),
            },
            self.translucent,
        ) {
            Ok(resources) => resources,
            Err(err) => {
                // The old swapchain is gone. Keep the requested size and mark
                // the renderer for retry so the next frame does not try to
                // acquire from or present a destroyed swapchain.
                self.extent = vk::Extent2D {
                    width: 0,
                    height: 0,
                };
                self.needs_recreate = true;
                return Err(err);
            }
        };

        self.swapchain = resources.swapchain;
        self.swapchain_images = resources.images;
        self.image_views = resources.views;
        self.surface_format = resources.format;
        self.extent = resources.extent;
        self.composite_alpha = resources.composite_alpha;
        self.render_finished = resources.render_finished;
        self.images_in_flight = vec![vk::Fence::null(); self.swapchain_images.len()];
        self.needs_recreate = false;
        self.create_render_targets()
    }

    fn destroy_render_targets(&mut self) {
        // SAFETY: the caller has waited the device idle, so no queue operation
        // references these objects.
        unsafe {
            for &framebuffer in &self.framebuffers {
                self.device.destroy_framebuffer(framebuffer, None);
            }
            for pipeline in [
                self.glyph_pipeline,
                self.solid_pipeline,
                self.opaque_pipeline,
                self.image_pipeline,
                self.trail_pipeline,
                self.blur_pipeline,
                self.composite_pipeline,
                self.composite_layer_pipeline,
            ] {
                if pipeline != vk::Pipeline::null() {
                    self.device.destroy_pipeline(pipeline, None);
                }
            }
            if self.trail_pipeline_layout != vk::PipelineLayout::null() {
                self.device
                    .destroy_pipeline_layout(self.trail_pipeline_layout, None);
            }
            if self.pipeline_layout != vk::PipelineLayout::null() {
                self.device
                    .destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.render_pass != vk::RenderPass::null() {
                self.device.destroy_render_pass(self.render_pass, None);
            }
            if self.load_render_pass != vk::RenderPass::null() {
                self.device.destroy_render_pass(self.load_render_pass, None);
            }
        }
        self.framebuffers.clear();
        self.glyph_pipeline = vk::Pipeline::null();
        self.solid_pipeline = vk::Pipeline::null();
        self.opaque_pipeline = vk::Pipeline::null();
        self.image_pipeline = vk::Pipeline::null();
        self.trail_pipeline = vk::Pipeline::null();
        self.blur_pipeline = vk::Pipeline::null();
        self.composite_pipeline = vk::Pipeline::null();
        self.composite_layer_pipeline = vk::Pipeline::null();
        self.trail_pipeline_layout = vk::PipelineLayout::null();
        self.pipeline_layout = vk::PipelineLayout::null();
        self.render_pass = vk::RenderPass::null();
        self.load_render_pass = vk::RenderPass::null();
    }

    fn destroy_swapchain_resources(&mut self) {
        // SAFETY: the caller has waited the device idle, so no queue operation
        // references these objects. Handles are cleared or replaced below.
        unsafe {
            for &view in &self.image_views {
                self.device.destroy_image_view(view, None);
            }
            for &semaphore in &self.render_finished {
                self.device.destroy_semaphore(semaphore, None);
            }
            if self.swapchain != vk::SwapchainKHR::null() {
                self.swapchain_fn.destroy_swapchain(self.swapchain, None);
            }
        }
        self.image_views.clear();
        self.render_finished.clear();
        self.swapchain_images.clear();
        self.images_in_flight.clear();
        self.swapchain = vk::SwapchainKHR::null();
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: destruction is ordered so children are gone before parents:
        // device work, GPU textures and staging, render targets, swapchain,
        // command pool, device, surface, and finally the instance. `entry` is
        // dropped last by field order after this function returns.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.compositor = None;
            self.cell_texture = None;
            self.image_textures.clear();
            self.atlas_textures.clear();
            self.dummy_texture = None;
            for slot in &mut self.slots {
                slot.instances = None;
                slot.staging.clear();
            }
            self.destroy_render_targets();
            self.destroy_swapchain_resources();
            for &semaphore in &self.image_available {
                self.device.destroy_semaphore(semaphore, None);
            }
            for &fence in &self.in_flight_fences {
                self.device.destroy_fence(fence, None);
            }
            self.device.destroy_fence(self.upload_fence, None);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_sampler(self.nearest_sampler, None);
            self.device.destroy_sampler(self.linear_sampler, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.device
                .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.composite_set_layout, None);
            self.device
                .destroy_pipeline_layout(self.blur_pipeline_layout, None);
            self.device
                .destroy_pipeline_layout(self.composite_pipeline_layout, None);
            self.device.destroy_device(None);
            self.surface_fn.destroy_surface(self.surface, None);
            if let Some(validation) = &self.validation {
                validation
                    .debug_utils
                    .destroy_debug_utils_messenger(validation.messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

struct SwapchainResources {
    swapchain: vk::SwapchainKHR,
    format: vk::SurfaceFormatKHR,
    extent: vk::Extent2D,
    composite_alpha: vk::CompositeAlphaFlagsKHR,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    render_finished: Vec<vk::Semaphore>,
}

fn pick_physical_device(
    instance: &ash::Instance,
    surface_fn: &khr::surface::Instance,
    surface: vk::SurfaceKHR,
) -> Result<(vk::PhysicalDevice, u32)> {
    // SAFETY: `instance` is a valid Vulkan instance.
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|err| anyhow!("failed to enumerate Vulkan physical devices: {err:?}"))?;
    if devices.is_empty() {
        bail!("no Vulkan physical devices are available");
    }

    for physical_device in devices {
        // SAFETY: the physical device came from this instance.
        let extensions = unsafe { instance.enumerate_device_extension_properties(physical_device) }
            .map_err(|err| anyhow!("failed to enumerate Vulkan device extensions: {err:?}"))?;
        let has_swapchain = extensions.iter().any(|extension| {
            // SAFETY: Vulkan guarantees `extension_name` is a NUL-terminated
            // string for every returned extension property.
            let name = unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) };
            name == khr::swapchain::NAME
        });
        if !has_swapchain {
            continue;
        }

        // SAFETY: the physical device and surface are valid.
        let Ok(formats) =
            (unsafe { surface_fn.get_physical_device_surface_formats(physical_device, surface) })
        else {
            continue;
        };
        // SAFETY: as above.
        let Ok(present_modes) = (unsafe {
            surface_fn.get_physical_device_surface_present_modes(physical_device, surface)
        }) else {
            continue;
        };
        if formats.is_empty() || present_modes.is_empty() {
            continue;
        }

        // SAFETY: as above.
        let Ok(capabilities) = (unsafe {
            surface_fn.get_physical_device_surface_capabilities(physical_device, surface)
        }) else {
            continue;
        };
        let required_usage = vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC;
        if !capabilities.supported_usage_flags.contains(required_usage) {
            continue;
        }

        // SAFETY: the physical device is valid.
        let families =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        for (index, family) in families.iter().enumerate() {
            if !family.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                continue;
            }
            // SAFETY: the queue family index came from this device.
            let present_supported = unsafe {
                surface_fn.get_physical_device_surface_support(
                    physical_device,
                    index as u32,
                    surface,
                )
            };
            if present_supported == Ok(true) {
                return Ok((physical_device, index as u32));
            }
        }
    }

    bail!("no Vulkan device supports graphics, presentation, and the swapchain extension")
}

fn create_swapchain_resources(
    surface_fn: &khr::surface::Instance,
    swapchain_fn: &khr::swapchain::Device,
    device: &ash::Device,
    physical_device: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
    requested: vk::Extent2D,
    translucent: bool,
) -> Result<SwapchainResources> {
    // SAFETY: all handles are valid and belong to the same instance/device.
    let capabilities =
        unsafe { surface_fn.get_physical_device_surface_capabilities(physical_device, surface) }
            .map_err(|err| anyhow!("failed to query Vulkan surface capabilities: {err:?}"))?;
    // SAFETY: as above.
    let formats =
        unsafe { surface_fn.get_physical_device_surface_formats(physical_device, surface) }
            .map_err(|err| anyhow!("failed to query Vulkan surface formats: {err:?}"))?;
    // SAFETY: as above.
    let present_modes =
        unsafe { surface_fn.get_physical_device_surface_present_modes(physical_device, surface) }
            .map_err(|err| anyhow!("failed to query Vulkan present modes: {err:?}"))?;
    if formats.is_empty() {
        bail!("the Vulkan surface reported no supported formats");
    }

    let format = choose_surface_format(&formats);
    let extent = choose_extent(&capabilities, requested);
    let composite_alpha =
        choose_composite_alpha(&capabilities.supported_composite_alpha, translucent);
    let image_count = choose_image_count(&capabilities);

    // FIFO is always supported for a presentable surface and keeps the frame
    // cadence predictable.
    if !present_modes.contains(&vk::PresentModeKHR::FIFO) {
        bail!("the Vulkan surface does not support FIFO presentation");
    }

    let pre_transform = if capabilities
        .supported_transforms
        .contains(capabilities.current_transform)
    {
        capabilities.current_transform
    } else {
        vk::SurfaceTransformFlagsKHR::IDENTITY
    };

    let create_info = vk::SwapchainCreateInfoKHR::default()
        .surface(surface)
        .min_image_count(image_count)
        .image_format(format.format)
        .image_color_space(format.color_space)
        .image_extent(extent)
        .image_array_layers(1)
        .image_usage(
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::TRANSFER_SRC,
        )
        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
        .pre_transform(pre_transform)
        .composite_alpha(composite_alpha)
        .present_mode(vk::PresentModeKHR::FIFO)
        .clipped(true)
        .old_swapchain(vk::SwapchainKHR::null());

    // SAFETY: the create info and all referenced handles are valid; the
    // caller has waited for prior swapchain work.
    let swapchain = unsafe { swapchain_fn.create_swapchain(&create_info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan swapchain: {err:?}"))?;
    // SAFETY: the swapchain was just created and images are owned by it.
    let images = match unsafe { swapchain_fn.get_swapchain_images(swapchain) } {
        Ok(images) => images,
        Err(err) => {
            // SAFETY: the swapchain and no image views exist yet.
            unsafe { swapchain_fn.destroy_swapchain(swapchain, None) };
            return Err(anyhow!("failed to get Vulkan swapchain images: {err:?}"));
        }
    };

    let mut views = Vec::with_capacity(images.len());
    for &image in &images {
        match create_image_view(device, image, format.format) {
            Ok(view) => views.push(view),
            Err(err) => {
                // SAFETY: the swapchain and views are not used after this
                // failure path.
                unsafe {
                    for &view in &views {
                        device.destroy_image_view(view, None);
                    }
                    swapchain_fn.destroy_swapchain(swapchain, None);
                }
                return Err(err);
            }
        }
    }

    let mut render_finished = Vec::with_capacity(images.len());
    for _ in 0..images.len() {
        match create_semaphore(device) {
            Ok(semaphore) => render_finished.push(semaphore),
            Err(err) => {
                // SAFETY: the swapchain and created children are not used
                // after this failure path.
                unsafe {
                    for &view in &views {
                        device.destroy_image_view(view, None);
                    }
                    for &semaphore in &render_finished {
                        device.destroy_semaphore(semaphore, None);
                    }
                    swapchain_fn.destroy_swapchain(swapchain, None);
                }
                return Err(err);
            }
        }
    }

    Ok(SwapchainResources {
        swapchain,
        format,
        extent,
        composite_alpha,
        images,
        views,
        render_finished,
    })
}

fn create_render_pass(device: &ash::Device, format: vk::Format) -> Result<vk::RenderPass> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR);
    let color_reference = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_attachments = [color_reference];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_attachments);
    let dependency = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
    let attachments = [attachment];
    let subpasses = [subpass];
    let dependencies = [dependency];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_render_pass(&info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan render pass: {err:?}"))
}

fn create_load_render_pass(device: &ash::Device, format: vk::Format) -> Result<vk::RenderPass> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR);
    let color_reference = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_attachments = [color_reference];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_attachments);
    let dependency = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
    let attachments = [attachment];
    let subpasses = [subpass];
    let dependencies = [dependency];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_render_pass(&info, None) }
        .map_err(|err| anyhow!("failed to create the load render pass: {err:?}"))
}

fn create_compositor_render_pass(
    device: &ash::Device,
    format: vk::Format,
    load_op: vk::AttachmentLoadOp,
    final_layout: vk::ImageLayout,
) -> Result<vk::RenderPass> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(load_op)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .final_layout(final_layout);
    let color_reference = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_attachments = [color_reference];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_attachments);
    let dependency = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
    let attachments = [attachment];
    let subpasses = [subpass];
    let dependencies = [dependency];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&dependencies);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_render_pass(&info, None) }
        .map_err(|err| anyhow!("failed to create the compositor render pass: {err:?}"))
}

fn create_framebuffers(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    views: &[vk::ImageView],
    extent: vk::Extent2D,
) -> Result<Vec<vk::Framebuffer>> {
    let mut framebuffers = Vec::with_capacity(views.len());
    for &view in views {
        let attachments = [view];
        let info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&attachments)
            .width(extent.width.max(1))
            .height(extent.height.max(1))
            .layers(1);
        // SAFETY: the view matches the render pass attachment format and the
        // framebuffer extent matches the swapchain.
        match unsafe { device.create_framebuffer(&info, None) } {
            Ok(framebuffer) => framebuffers.push(framebuffer),
            Err(err) => {
                // SAFETY: created framebuffers are unused after this error.
                unsafe {
                    for &framebuffer in &framebuffers {
                        device.destroy_framebuffer(framebuffer, None);
                    }
                }
                return Err(anyhow!("failed to create a Vulkan framebuffer: {err:?}"));
            }
        }
    }
    Ok(framebuffers)
}

fn create_descriptor_set_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout> {
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan descriptor layout: {err:?}"))
}

fn create_composite_set_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout> {
    let bindings: [vk::DescriptorSetLayoutBinding; 3] = std::array::from_fn(|index| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(index as u32)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
    });
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|err| anyhow!("failed to create the composite descriptor layout: {err:?}"))
}

fn create_descriptor_pool(device: &ash::Device) -> Result<vk::DescriptorPool> {
    let sizes = [vk::DescriptorPoolSize::default()
        .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(2048)];
    let info = vk::DescriptorPoolCreateInfo::default()
        .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
        .max_sets(1024)
        .pool_sizes(&sizes);
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_descriptor_pool(&info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan descriptor pool: {err:?}"))
}

fn create_sampler(device: &ash::Device, nearest: bool) -> Result<vk::Sampler> {
    let filter = if nearest {
        vk::Filter::NEAREST
    } else {
        vk::Filter::LINEAR
    };
    let info = vk::SamplerCreateInfo::default()
        .mag_filter(filter)
        .min_filter(filter)
        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .min_lod(0.0)
        .max_lod(0.0)
        .anisotropy_enable(false);
    // SAFETY: the create info has no borrowed pointers.
    unsafe { device.create_sampler(&info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan sampler: {err:?}"))
}

fn create_pipeline_layout(
    device: &ash::Device,
    set_layout: vk::DescriptorSetLayout,
    push_size: u32,
) -> Result<vk::PipelineLayout> {
    let set_layouts = [set_layout];
    let range = vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(push_size);
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(&set_layouts)
        .push_constant_ranges(std::slice::from_ref(&range));
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_pipeline_layout(&info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan pipeline layout: {err:?}"))
}

fn create_trail_pipeline_layout(device: &ash::Device) -> Result<vk::PipelineLayout> {
    let range = vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(size_of::<TrailPushConstants>() as u32);
    let info =
        vk::PipelineLayoutCreateInfo::default().push_constant_ranges(std::slice::from_ref(&range));
    // SAFETY: the create info borrows locals that outlive this call.
    unsafe { device.create_pipeline_layout(&info, None) }
        .map_err(|err| anyhow!("failed to create the Vulkan trail pipeline layout: {err:?}"))
}

fn create_shader_module(device: &ash::Device, code: &[u32]) -> Result<vk::ShaderModule> {
    let info = vk::ShaderModuleCreateInfo::default().code(code);
    // SAFETY: `code` is valid SPIR-V with a length that is a multiple of four.
    unsafe { device.create_shader_module(&info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan shader module: {err:?}"))
}

fn load_spirv(bytes: &[u8]) -> Result<Vec<u32>> {
    let mut cursor = std::io::Cursor::new(bytes);
    ash::util::read_spv(&mut cursor).context("failed to read embedded SPIR-V")
}

#[allow(clippy::too_many_arguments)]
fn transition_image(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(color_subresource())
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    // SAFETY: the image belongs to this device and the layouts match the
    // caller's tracked state.
    unsafe {
        device.cmd_pipeline_barrier(
            command_buffer,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        )
    };
}

#[allow(clippy::too_many_arguments)]
fn copy_buffer_to_image_region(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    buffer: vk::Buffer,
    buffer_offset: u64,
    image: vk::Image,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) {
    let region = vk::BufferImageCopy::default()
        .buffer_offset(buffer_offset)
        .buffer_row_length(width)
        .buffer_image_height(height)
        .image_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .base_array_layer(0)
                .layer_count(1),
        )
        .image_offset(vk::Offset3D {
            x: x as i32,
            y: y as i32,
            z: 0,
        })
        .image_extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        });
    // SAFETY: the buffer is TRANSFER_SRC and the image is TRANSFER_DST with a
    // matching subresource.
    unsafe {
        device.cmd_copy_buffer_to_image(
            command_buffer,
            buffer,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[region],
        )
    };
}

fn create_image_view(
    device: &ash::Device,
    image: vk::Image,
    format: vk::Format,
) -> Result<vk::ImageView> {
    let create_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .components(vk::ComponentMapping::default())
        .subresource_range(color_subresource());
    // SAFETY: `image` came from the swapchain and `format` matches its
    // creation format.
    unsafe { device.create_image_view(&create_info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan swapchain image view: {err:?}"))
}

fn color_subresource() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

fn memory_type_index(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
    preferred: vk::MemoryPropertyFlags,
) -> Result<u32> {
    // SAFETY: the physical device came from this instance.
    let properties = unsafe { instance.get_physical_device_memory_properties(physical_device) };
    let matches = |index: u32, flags: vk::MemoryPropertyFlags| {
        type_bits & (1 << index) != 0
            && properties.memory_types[index as usize]
                .property_flags
                .contains(flags)
    };
    for index in 0..properties.memory_type_count {
        if matches(index, required | preferred) {
            return Ok(index);
        }
    }
    for index in 0..properties.memory_type_count {
        if matches(index, required) {
            return Ok(index);
        }
    }
    bail!("no Vulkan memory type matches the required properties")
}

fn create_semaphore(device: &ash::Device) -> Result<vk::Semaphore> {
    let create_info = vk::SemaphoreCreateInfo::default();
    // SAFETY: semaphore creation has no borrowed state.
    unsafe { device.create_semaphore(&create_info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan semaphore: {err:?}"))
}

fn create_fence(device: &ash::Device, signaled: bool) -> Result<vk::Fence> {
    let mut create_info = vk::FenceCreateInfo::default();
    if signaled {
        create_info = create_info.flags(vk::FenceCreateFlags::SIGNALED);
    }
    // SAFETY: fence creation has no borrowed state.
    unsafe { device.create_fence(&create_info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan fence: {err:?}"))
}

fn choose_surface_format(formats: &[vk::SurfaceFormatKHR]) -> vk::SurfaceFormatKHR {
    // Pre-1.1 surfaces may return a single UNDEFINED format meaning "any
    // format is acceptable". Use our preferred SRGB format with the reported
    // color space.
    if formats.len() == 1 && formats[0].format == vk::Format::UNDEFINED {
        return vk::SurfaceFormatKHR {
            format: vk::Format::B8G8R8A8_SRGB,
            color_space: formats[0].color_space,
        };
    }

    // Prefer a supported format that also offers the standard sRGB color
    // space; the pipeline assumes sRGB input for `*_SRGB` formats.
    for format in FORMAT_PREFERENCES {
        if let Some(surface_format) = formats
            .iter()
            .find(|candidate| {
                candidate.format == format
                    && candidate.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .copied()
        {
            return surface_format;
        }
    }
    for format in FORMAT_PREFERENCES {
        if let Some(surface_format) = formats
            .iter()
            .find(|candidate| candidate.format == format)
            .copied()
        {
            return surface_format;
        }
    }

    formats[0]
}

fn choose_extent(
    capabilities: &vk::SurfaceCapabilitiesKHR,
    requested: vk::Extent2D,
) -> vk::Extent2D {
    let current = capabilities.current_extent;
    if current.width != u32::MAX
        && current.height != u32::MAX
        && current.width > 0
        && current.height > 0
    {
        return current;
    }
    vk::Extent2D {
        width: requested.width.max(1).clamp(
            capabilities.min_image_extent.width,
            capabilities.max_image_extent.width,
        ),
        height: requested.height.max(1).clamp(
            capabilities.min_image_extent.height,
            capabilities.max_image_extent.height,
        ),
    }
}

fn choose_composite_alpha(
    supported: &vk::CompositeAlphaFlagsKHR,
    translucent: bool,
) -> vk::CompositeAlphaFlagsKHR {
    // PRE_MULTIPLIED gives the compositor a translucent surface with the
    // alpha in the cleared image. OPAQUE is the portable fallback when a
    // compositor cannot accept translucency (or the window is opaque).
    let preferences = if translucent {
        [
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::INHERIT,
        ]
    } else {
        [
            vk::CompositeAlphaFlagsKHR::OPAQUE,
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
            vk::CompositeAlphaFlagsKHR::INHERIT,
        ]
    };
    preferences
        .into_iter()
        .find(|alpha| supported.contains(*alpha))
        .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE)
}

fn choose_image_count(capabilities: &vk::SurfaceCapabilitiesKHR) -> u32 {
    // One more than the minimum lets the CPU record while a frame is queued.
    // Prefer at least two, but never exceed the surface's advertised maximum.
    let desired = capabilities.min_image_count.saturating_add(1).max(2);
    if capabilities.max_image_count == 0 {
        desired
    } else {
        desired
            .min(capabilities.max_image_count)
            .max(capabilities.min_image_count)
    }
}

fn format_is_srgb(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_SRGB
            | vk::Format::R8G8B8A8_SRGB
            | vk::Format::A8B8G8R8_SRGB_PACK32
            | vk::Format::B8G8R8_SRGB
            | vk::Format::R8G8B8_SRGB
    )
}

fn clear_color(format: vk::Format, rgb: [u8; 3], opacity: f32, premultiplied: bool) -> [f32; 4] {
    // `vkCmdClearColorImage` and render-pass clears treat floating-point clear
    // values as linear for sRGB images, so convert configured sRGB components
    // before clearing.
    let srgb = format_is_srgb(format);
    let alpha = if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let convert = |channel: u8| {
        let value = f32::from(channel) / 255.0;
        let linear = if srgb {
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        } else {
            value
        };
        if premultiplied {
            linear * alpha
        } else {
            linear
        }
    };
    [convert(rgb[0]), convert(rgb[1]), convert(rgb[2]), alpha]
}

fn write_ppm(
    path: &std::path::Path,
    bytes: &[u8],
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut file = std::fs::File::create(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    write!(file, "P6\n{width} {height}\n255\n").context("failed to write the PPM header")?;
    let bgra = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
    );
    let pixels = width as usize * height as usize;
    let mut rgb = Vec::with_capacity(pixels * 3);
    for pixel in bytes.as_chunks::<4>().0.iter().take(pixels) {
        if bgra {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        } else {
            rgb.extend_from_slice(&[pixel[0], pixel[1], pixel[2]]);
        }
    }
    file.write_all(&rgb).context("failed to write PPM pixels")?;
    Ok(())
}

/// Return `(distinct colors, non-background pixels)` for the debug report.
fn ppm_stats(bytes: &[u8], format: vk::Format) -> (usize, usize) {
    let bgra = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
    );
    let pixels: Vec<[u8; 3]> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| {
            if bgra {
                [pixel[2], pixel[1], pixel[0]]
            } else {
                [pixel[0], pixel[1], pixel[2]]
            }
        })
        .collect();
    let colors: HashSet<[u8; 3]> = pixels.iter().copied().collect();
    let background = pixels.first().copied().unwrap_or([0; 3]);
    let non_background = pixels.iter().filter(|pixel| **pixel != background).count();
    (colors.len(), non_background)
}
