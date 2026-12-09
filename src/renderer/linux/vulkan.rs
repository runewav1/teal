//! Minimal native Vulkan surface and swapchain for the Linux backend.
//!
//! This is the increment-1 rendering path: it creates the Vulkan instance,
//! window surface, logical device, and swapchain, and clears every presented
//! image to one color. Text, glyph atlases, images, and cursor trails are
//! deliberately absent and will be layered on top of this surface next.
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
//! Set `TEAL_VULKAN_DEBUG=1` to print the selected device, format, extent, and
//! composite alpha at startup.

use std::ffi::CStr;

use anyhow::{Context, Result, anyhow, bail};
use ash::khr;
use ash::vk;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::Window;

/// Frames the CPU may record ahead of the GPU. Increment 1 only records one
/// clear, but the slot structure is the one the text pipeline will reuse.
const FRAMES_IN_FLIGHT: usize = 2;

/// Formats ordered by preference. Color-space selection picks
/// `SRGB_NONLINEAR` when it is offered for the same format.
const FORMAT_PREFERENCES: [vk::Format; 4] = [
    vk::Format::B8G8R8A8_SRGB,
    vk::Format::R8G8B8A8_SRGB,
    vk::Format::B8G8R8A8_UNORM,
    vk::Format::R8G8B8A8_UNORM,
];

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

    image_available: Vec<vk::Semaphore>,
    render_finished: Vec<vk::Semaphore>,
    in_flight_fences: Vec<vk::Fence>,
    images_in_flight: Vec<vk::Fence>,
    image_layouts: Vec<vk::ImageLayout>,
    frame: usize,

    swapchain: vk::SwapchainKHR,
    swapchain_images: Vec<vk::Image>,
    image_views: Vec<vk::ImageView>,
    surface_format: vk::SurfaceFormatKHR,
    extent: vk::Extent2D,
    composite_alpha: vk::CompositeAlphaFlagsKHR,
    /// Preferred at creation time from the initial backdrop options. Changing
    /// this at runtime would require recreating the swapchain; increment 1
    /// keeps the creation-time choice and documents the limitation.
    translucent: bool,
    requested_width: u32,
    requested_height: u32,
    /// Set when a swapchain recreate failed after the old one was released.
    /// The next resize/render retries instead of presenting a null swapchain.
    needs_recreate: bool,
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
        let extension_ptrs = extensions.to_vec();

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"teal")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"teal")
            .api_version(vk::API_VERSION_1_0);
        let instance_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&extension_ptrs);
        // SAFETY: `instance_info` only borrows locals that outlive this call;
        // `extension_ptrs` contains valid NUL-terminated extension names from
        // ash-window.
        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .map_err(|err| anyhow!("failed to create the Vulkan instance: {err:?}"))?;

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
                // after this failure path.
                unsafe { instance.destroy_instance(None) };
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
            .command_buffer_count(FRAMES_IN_FLIGHT as u32);
        // SAFETY: the pool is valid and the requested count is small.
        let command_buffers = unsafe { device.allocate_command_buffers(&alloc_info) }
            .map_err(|err| anyhow!("failed to allocate Vulkan command buffers: {err:?}"))?;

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

        Ok(Self {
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
            image_available,
            render_finished: swapchain.render_finished,
            in_flight_fences,
            images_in_flight: vec![vk::Fence::null(); swapchain.images.len()],
            image_layouts: vec![vk::ImageLayout::UNDEFINED; swapchain.images.len()],
            frame: 0,
            swapchain: swapchain.swapchain,
            swapchain_images: swapchain.images,
            image_views: swapchain.views,
            surface_format: swapchain.format,
            extent: swapchain.extent,
            composite_alpha: swapchain.composite_alpha,
            translucent,
            requested_width,
            requested_height,
            needs_recreate: false,
        })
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

    /// Clear the next swapchain image to `rgb` with `opacity`, then present it.
    pub(crate) fn render_clear(&mut self, rgb: [u8; 3], opacity: f32) -> Result<()> {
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
        if image_index >= self.swapchain_images.len()
            || image_index >= self.image_layouts.len()
            || image_index >= self.render_finished.len()
        {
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

        let command_buffer = self.command_buffers[slot];
        let old_layout = self.image_layouts[image_index];
        self.record_clear(
            command_buffer,
            self.swapchain_images[image_index],
            old_layout,
            rgb,
            opacity,
        )?;
        self.image_layouts[image_index] = vk::ImageLayout::PRESENT_SRC_KHR;

        let wait_semaphores = [self.image_available[slot]];
        let signal_semaphores = [self.render_finished[image_index]];
        let wait_stages = [vk::PipelineStageFlags::TRANSFER];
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

    fn record_clear(
        &self,
        command_buffer: vk::CommandBuffer,
        image: vk::Image,
        old_layout: vk::ImageLayout,
        rgb: [u8; 3],
        opacity: f32,
    ) -> Result<()> {
        let subresource = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1);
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

        let (src_stage, src_access) = if old_layout == vk::ImageLayout::UNDEFINED {
            (
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::AccessFlags::empty(),
            )
        } else {
            (
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::empty(),
            )
        };
        let to_transfer = vk::ImageMemoryBarrier::default()
            .old_layout(old_layout)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(subresource)
            .src_access_mask(src_access)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
        // SAFETY: the barrier refers to this swapchain image and the source
        // layout is the one tracked for this image. The acquire semaphore
        // synchronizes the presentation engine's previous use.
        unsafe {
            self.device.cmd_pipeline_barrier(
                command_buffer,
                src_stage,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_transfer],
            )
        };

        let clear_value = clear_color(
            self.surface_format.format,
            rgb,
            opacity,
            self.composite_alpha
                .contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED),
        );
        // SAFETY: the image is in TRANSFER_DST_OPTIMAL and was created with
        // TRANSFER_DST usage (checked during device selection).
        unsafe {
            self.device.cmd_clear_color_image(
                command_buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &clear_value,
                &[subresource],
            )
        };

        let to_present = vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(subresource)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty());
        // SAFETY: the clear above wrote the image; this barrier publishes
        // those writes before the present operation reads the image.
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

        // SAFETY: every recorded operation above targets valid objects owned
        // by this renderer.
        unsafe { self.device.end_command_buffer(command_buffer) }
            .map_err(|err| anyhow!("failed to end the Vulkan command buffer: {err:?}"))?;
        Ok(())
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        // SAFETY: waiting the device idle makes every queue operation that may
        // reference the swapchain images complete before destruction.
        unsafe { self.device.device_wait_idle() }
            .map_err(|err| anyhow!("failed to wait for the Vulkan device: {err:?}"))?;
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
        self.image_layouts = vec![vk::ImageLayout::UNDEFINED; self.swapchain_images.len()];
        self.needs_recreate = false;
        Ok(())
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
        self.image_layouts.clear();
        self.swapchain = vk::SwapchainKHR::null();
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: destruction is ordered so children are gone before parents:
        // device work, per-image resources, command pool, device, surface, and
        // finally the instance. `entry` is dropped last by field order after
        // this function returns.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.destroy_swapchain_resources();
            for &semaphore in &self.image_available {
                self.device.destroy_semaphore(semaphore, None);
            }
            for &semaphore in &self.render_finished {
                self.device.destroy_semaphore(semaphore, None);
            }
            for &fence in &self.in_flight_fences {
                self.device.destroy_fence(fence, None);
            }
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.surface_fn.destroy_surface(self.surface, None);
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
        let required_usage =
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST;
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
    // cadence predictable. MAILBOX can be added later once swapchain
    // recreation paths have been exercised on real compositors.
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
        .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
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

fn create_image_view(
    device: &ash::Device,
    image: vk::Image,
    format: vk::Format,
) -> Result<vk::ImageView> {
    let subresource = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1);
    let create_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .components(vk::ComponentMapping::default())
        .subresource_range(subresource);
    // SAFETY: `image` came from the swapchain and `format` matches its
    // creation format.
    unsafe { device.create_image_view(&create_info, None) }
        .map_err(|err| anyhow!("failed to create a Vulkan swapchain image view: {err:?}"))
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
    // space; the clear path assumes sRGB input for `*_SRGB` formats.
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

fn clear_color(
    format: vk::Format,
    rgb: [u8; 3],
    opacity: f32,
    premultiplied: bool,
) -> vk::ClearColorValue {
    // `vkCmdClearColorImage` treats floating-point clear values as linear for
    // sRGB images, so convert configured sRGB components before clearing.
    let srgb = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB
            | vk::Format::R8G8B8A8_SRGB
            | vk::Format::A8B8G8R8_SRGB_PACK32
            | vk::Format::B8G8R8_SRGB
            | vk::Format::R8G8B8_SRGB
    );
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
    vk::ClearColorValue {
        float32: [convert(rgb[0]), convert(rgb[1]), convert(rgb[2]), alpha],
    }
}
