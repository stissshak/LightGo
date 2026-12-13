//! The public renderer: owns every Vulkan object and draws one frame per call.
//!
//! Milestone 2 draws a single triangle with **ray tracing**: a compute shader shoots one
//! ray per pixel at a top-level acceleration structure (TLAS) holding one instance of a
//! one-triangle BLAS. See `docs/learn/03-ray-tracing-basics.md`.
//!
//! One frame, in order (see `docs/learn/01-vulkan-basics.md` for the basic picture):
//! 1. wait for this frame slot's fence (the GPU finished using it 2 frames ago);
//! 2. acquire a swapchain image (GPU signals `image_available` when it is really free);
//! 3. record a command buffer:
//!    a. write this frame's TLAS instance list (rotated triangle) and rebuild the TLAS,
//!    then barrier: AS build writes -> compute shader AS reads;
//!    b. storage image -> GENERAL, dispatch the ray query compute shader into it;
//!    c. storage image -> TRANSFER_SRC, swapchain image -> TRANSFER_DST, blit (converts
//!    RGBA16F linear to the swapchain's sRGB format), optionally copy to a screenshot
//!    buffer, then swapchain image -> PRESENT_SRC;
//! 4. submit: wait `image_available` (only at the blit stage, so the ray tracing work can
//!    start before the image is free), signal `render_finished[image]` and the fence;
//! 5. present: wait `render_finished[image]`, then show the image.

use std::path::PathBuf;

use anyhow::{Context, Result};
use ash::vk;
use lg_math::{Mat4, Vec3, camera};
use raw_window_handle::HasDisplayHandle;

use crate::screenshot;
use crate::trace_pass::{STORAGE_FORMAT, TracePass, TracePushConstants};
use crate::vulkan::accel::{self, AccelerationStructure, FrameTlas, TriangleMesh};
use crate::vulkan::device::Device;
use crate::vulkan::frame::{FRAMES_IN_FLIGHT, Frame};
use crate::vulkan::instance::Instance;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation};
use crate::vulkan::surface::Surface;
use crate::vulkan::swapchain::{PresentMode, Swapchain, color_subresource_range};

/// Which present mode to ask for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentModePreference {
    /// FIFO: vsync, no tearing, capped at the display refresh rate. Always available.
    #[default]
    Vsync,
    /// MAILBOX: uncapped rendering without tearing; falls back to FIFO when unsupported.
    Mailbox,
}

/// Renderer settings.
#[derive(Debug, Clone, Default)]
pub struct RendererOptions {
    pub present_mode: PresentModePreference,
}

/// The hard-coded Milestone 2 triangle, in its local space (x right, y up, z towards the
/// camera). Each vertex is just a position; see `accel::TriangleMesh` for richer vertices.
const TRIANGLE_POSITIONS: [[f32; 3]; 3] = [[-0.8, -0.6, 0.0], [0.8, -0.6, 0.0], [0.0, 0.8, 0.0]];
const TRIANGLE_INDICES: [u32; 3] = [0, 1, 2];
/// Rotation speed of the triangle around the vertical axis.
const SPIN_RADIANS_PER_SECOND: f32 = 0.6;
/// Instances one TLAS can hold. One is all Milestone 2 needs.
const MAX_INSTANCES: u32 = 16;

/// The Vulkan renderer.
pub struct Renderer {
    // DROP ORDER MATTERS: Rust drops fields top to bottom, after `Drop::drop` (which waits
    // for the GPU to go idle). Children must go before their parents: everything holding
    // GPU memory -> allocator -> device -> surface -> instance. TLASes reference the BLAS
    // by address, so they go first.
    trace_pass: TracePass,
    /// Ray traced output, same size as the swapchain. `None` until the first swapchain.
    ///
    /// One image (not one per frame in flight) is enough: all GPU work runs in order on one
    /// queue and the barriers in `render_frame` order "blit of frame N" before "compute of
    /// frame N+1", so the frames never touch it at the same time.
    storage_image: Option<Image>,
    /// One TLAS per frame in flight, indexed by `frame_index` (see `accel::FrameTlas`).
    tlases: Vec<FrameTlas>,
    blas: AccelerationStructure,
    frames: Vec<Frame>,
    swapchain: Option<Swapchain>,
    allocator: GpuAllocator,
    device: Device,
    surface: Surface,
    instance: Instance,

    options: RendererOptions,
    window_size: (u32, u32),
    /// Which of the `FRAMES_IN_FLIGHT` slots we record next.
    frame_index: usize,
    /// Set when the swapchain no longer matches the window (resize, out of date...).
    needs_recreate: bool,
    /// Where to save a screenshot of the next rendered frame, if requested.
    screenshot_request: Option<PathBuf>,
}

impl Renderer {
    /// Create a renderer for `window` with default options (vsync).
    ///
    /// # Errors
    /// Fails if Vulkan 1.3 is unavailable, if no ray-tracing-capable GPU can present to the
    /// window (see [`crate::NoSuitableGpuError`]), or if any Vulkan object creation fails.
    pub fn new(window: &lg_platform::Window) -> Result<Self> {
        Self::with_options(window, RendererOptions::default())
    }

    /// Like [`Renderer::new`], with explicit options.
    ///
    /// # Errors
    /// See [`Renderer::new`].
    pub fn with_options(window: &lg_platform::Window, options: RendererOptions) -> Result<Self> {
        let instance = Instance::new(window.display_handle()?.as_raw())?;
        let surface = Surface::new(&instance, window)?;
        let device = Device::new(&instance, &surface)?;
        check_storage_format(&instance, &device)?;
        let allocator = GpuAllocator::new(&instance, &device)?;
        let frames = (0..FRAMES_IN_FLIGHT)
            .map(|_| Frame::new(&device))
            .collect::<Result<Vec<_>>>()
            .context("failed to create per-frame resources")?;

        let blas = build_triangle_blas(&device, &allocator)?;
        let tlases = (0..FRAMES_IN_FLIGHT)
            .map(|i| {
                FrameTlas::new(
                    &device,
                    &allocator,
                    &format!("TLAS frame {i}"),
                    MAX_INSTANCES,
                )
            })
            .collect::<Result<Vec<_>>>()
            .context("failed to create per-frame TLASes")?;
        let trace_pass = TracePass::new(&device, FRAMES_IN_FLIGHT)?;

        let mut renderer = Self {
            trace_pass,
            storage_image: None,
            tlases,
            blas,
            frames,
            swapchain: None,
            allocator,
            device,
            surface,
            instance,
            options,
            window_size: window.inner_size(),
            frame_index: 0,
            needs_recreate: true,
            screenshot_request: None,
        };
        renderer.recreate_swapchain()?;
        Ok(renderer)
    }

    /// Name of the GPU in use.
    #[must_use]
    pub fn gpu_name(&self) -> &str {
        &self.device.name
    }

    /// Tell the renderer the window's drawable size changed. `(0, 0)` (minimized) pauses
    /// rendering until the size becomes non-zero again.
    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != self.window_size {
            self.window_size = (width, height);
            self.needs_recreate = true;
        }
    }

    /// Save the next rendered frame as a PNG at `path`. The file is written (blocking
    /// briefly for the GPU) at the end of that [`Renderer::render_frame`] call.
    pub fn request_screenshot(&mut self, path: impl Into<PathBuf>) {
        self.screenshot_request = Some(path.into());
    }

    /// Render one frame: the ray traced triangle, rotated according to `time_seconds`
    /// (seconds since the start of the program).
    ///
    /// Does nothing while the window is minimized.
    ///
    /// # Errors
    /// Returns an error on unrecoverable Vulkan failures (e.g. device lost), or if a
    /// requested screenshot cannot be written.
    pub fn render_frame(&mut self, time_seconds: f32) -> Result<()> {
        if self.window_size.0 == 0 || self.window_size.1 == 0 {
            return Ok(()); // minimized: nothing to draw into
        }
        if self.needs_recreate || self.swapchain.is_none() {
            self.recreate_swapchain()?;
        }
        let (Some(swapchain), Some(storage)) = (&self.swapchain, &self.storage_image) else {
            return Ok(()); // the surface has zero area right now
        };
        let device = &self.device.device;
        let frame = &self.frames[self.frame_index];

        // 1. Wait until the GPU has finished the last submission that used this slot, so we
        //    may reset and re-record its command buffer and rewrite its TLAS instances.
        // SAFETY: the fence belongs to this device.
        unsafe { device.wait_for_fences(&[frame.in_flight], true, u64::MAX) }?;

        // 2. Ask the presentation engine for an image. The call returns an index right away,
        //    but the image may still be on screen: `image_available` is signalled once it
        //    is truly free, and the GPU waits on that before writing to it.
        // SAFETY: valid swapchain and an unsignalled semaphore (its last wait completed,
        // as proven by the fence above).
        let acquired = unsafe {
            swapchain.loader.acquire_next_image(
                swapchain.swapchain,
                u64::MAX,
                frame.image_available,
                vk::Fence::null(),
            )
        };
        let image_index = match acquired {
            Ok((index, suboptimal)) => {
                // Suboptimal: still usable (and the semaphore *will* be signalled, so we
                // must consume it by rendering), but recreate afterwards.
                self.needs_recreate |= suboptimal;
                index
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                // No image was acquired and nothing was signalled: just retry next frame.
                self.needs_recreate = true;
                return Ok(());
            }
            Err(err) => return Err(err).context("vkAcquireNextImageKHR failed"),
        };
        let swap_image = swapchain.images[image_index as usize];
        let render_finished = swapchain.render_finished[image_index as usize];
        let extent = swapchain.extent;

        // A screenshot needs a CPU-readable buffer for the copy recorded below.
        let readback = match &self.screenshot_request {
            Some(_) => Some(Buffer::new(
                &self.device,
                &self.allocator,
                "screenshot readback",
                u64::from(extent.width) * u64::from(extent.height) * 8, // RGBA16F
                vk::BufferUsageFlags::TRANSFER_DST,
                MemoryLocation::GpuToCpu,
            )?),
            None => None,
        };

        // Only reset the fence once we know we will submit work that signals it; resetting
        // and then bailing out (e.g. out-of-date) would make the next wait hang forever.
        // SAFETY: the fence is signalled and not in use by any pending submission.
        unsafe { device.reset_fences(&[frame.in_flight]) }?;

        // 3. Record commands.
        let cmd = frame.command_buffer;
        // SAFETY: the fence wait guarantees the GPU finished with this pool's buffer.
        unsafe {
            device.reset_command_pool(frame.command_pool, vk::CommandPoolResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                // We re-record every frame, so each recording is submitted exactly once.
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }

        // 3a. Move the triangle: new instance transform, TLAS rebuilt on the GPU.
        let transform = Mat4::from_rotation_y(time_seconds * SPIN_RADIANS_PER_SECOND);
        let instances = [accel::instance(&self.blas, transform, 0)];
        self.tlases[self.frame_index].record_build(&self.device, cmd, &instances)?;

        // 3b. Trace.
        record_to_general(device, cmd, storage.image);
        let push = camera_push_constants(extent, time_seconds);
        self.trace_pass.record(cmd, self.frame_index, &push, extent);

        // 3c. Copy to the swapchain image (and the screenshot buffer).
        record_blit_to_swapchain(device, cmd, storage, swap_image, readback.as_ref());
        // SAFETY: `cmd` is in the recording state.
        unsafe { device.end_command_buffer(cmd) }?;

        // 4. Submit to the graphics queue.
        let wait = [vk::SemaphoreSubmitInfo::default()
            .semaphore(frame.image_available)
            // Only the blit into the swapchain image must wait for it to be free. The TLAS
            // build and the ray tracing dispatch run earlier in the pipeline, so the GPU
            // can do them while the image is still being shown.
            .stage_mask(vk::PipelineStageFlags2::BLIT)];
        let signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(render_finished)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let command_buffers = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&wait)
            .command_buffer_infos(&command_buffers)
            .signal_semaphore_infos(&signal);
        // SAFETY: all handles are valid; the command buffer is fully recorded; the fence is
        // unsignalled.
        unsafe { device.queue_submit2(self.device.graphics_queue, &[submit], frame.in_flight) }
            .context("vkQueueSubmit2 failed")?;

        // 5. Present: the presentation engine waits for `render_finished`, then shows it.
        let wait_semaphores = [render_finished];
        let swapchains = [swapchain.swapchain];
        let indices = [image_index];
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&wait_semaphores)
            .swapchains(&swapchains)
            .image_indices(&indices);
        // SAFETY: the image was acquired this frame and is transitioned to PRESENT_SRC_KHR
        // by the submitted command buffer.
        match unsafe {
            swapchain
                .loader
                .queue_present(self.device.present_queue, &present)
        } {
            Ok(suboptimal) => self.needs_recreate |= suboptimal,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.needs_recreate = true,
            Err(err) => return Err(err).context("vkQueuePresentKHR failed"),
        }

        if let (Some(readback), Some(path)) = (readback, self.screenshot_request.take()) {
            // Rare one-off: simply block until this frame's GPU work is done.
            // SAFETY: the fence belongs to this device and was submitted above.
            unsafe { device.wait_for_fences(&[frame.in_flight], true, u64::MAX) }?;
            let pixels = readback
                .mapped()
                .context("screenshot buffer is not host-visible")?;
            let rgba8 = screenshot::rgba16f_to_srgb8(pixels);
            screenshot::save_png(&path, &rgba8, extent.width, extent.height)?;
            log::info!(
                "Screenshot saved to {} ({}x{})",
                path.display(),
                extent.width,
                extent.height
            );
            // `readback` is dropped here; the fence wait proved the GPU is done with it.
        }

        self.frame_index = (self.frame_index + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        // The old swapchain's images (and the storage image / descriptor sets we are about
        // to replace) may still be in use by in-flight frames. Waiting for the whole device
        // is the simplest correct answer; resizes are rare.
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        let present_mode = match self.options.present_mode {
            PresentModePreference::Vsync => PresentMode::Fifo,
            PresentModePreference::Mailbox => PresentMode::Mailbox,
        };
        let new = Swapchain::new(
            &self.instance,
            &self.device,
            &self.surface,
            self.window_size,
            present_mode,
            self.swapchain.as_ref(),
        )?;
        if let Some(swapchain) = &new {
            // The ray traced image always matches the swapchain size, so the blit is 1:1.
            let image = Image::new_2d(
                &self.device,
                &self.allocator,
                "ray traced output",
                swapchain.extent,
                STORAGE_FORMAT,
                // STORAGE: written by the compute shader. TRANSFER_SRC: blitted/copied out.
                vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
            )?;
            // Every frame's descriptor set points at the output image: repoint them all
            // (safe: the device is idle).
            for (i, tlas) in self.tlases.iter().enumerate() {
                self.trace_pass.write_set(i, tlas.accel.handle, image.view);
            }
            self.storage_image = Some(image);
        }
        // Assigning drops the old swapchain (after the new one was created from it).
        self.swapchain = new;
        self.needs_recreate = false;
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // Let the GPU finish everything before the fields (and their Vulkan objects) are
        // destroyed. Ignoring the error is all we can do in Drop (e.g. device lost).
        // SAFETY: valid device; no other thread uses it.
        if let Err(err) = unsafe { self.device.device.device_wait_idle() } {
            log::error!("vkDeviceWaitIdle failed during shutdown: {err}");
        }
        log::info!("Renderer shut down");
    }
}

/// Make sure the GPU can use [`STORAGE_FORMAT`] the way we do. Desktop GPUs all can; this
/// turns an obscure validation error into a clear message if one cannot.
fn check_storage_format(instance: &Instance, device: &Device) -> Result<()> {
    // SAFETY: plain query on a valid physical device.
    let props = unsafe {
        instance
            .instance
            .get_physical_device_format_properties(device.physical, STORAGE_FORMAT)
    };
    let needed = vk::FormatFeatureFlags::STORAGE_IMAGE
        | vk::FormatFeatureFlags::BLIT_SRC
        | vk::FormatFeatureFlags::TRANSFER_SRC;
    anyhow::ensure!(
        props.optimal_tiling_features.contains(needed),
        "GPU does not support {STORAGE_FORMAT:?} as a storage/blit-source image"
    );
    Ok(())
}

/// Upload the hard-coded triangle and build its BLAS. The vertex/index buffers are only
/// build inputs: the BLAS keeps its own copy of the geometry, so they are dropped here.
fn build_triangle_blas(device: &Device, allocator: &GpuAllocator) -> Result<AccelerationStructure> {
    // Build inputs are read through their device address, and must say so in their usage.
    let usage = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
        | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;
    let vertices = Buffer::new_with_data(
        device,
        allocator,
        "triangle vertices",
        &TRIANGLE_POSITIONS,
        usage,
    )?;
    let indices = Buffer::new_with_data(
        device,
        allocator,
        "triangle indices",
        &TRIANGLE_INDICES,
        usage,
    )?;
    accel::build_blas(
        device,
        allocator,
        "triangle BLAS",
        &TriangleMesh {
            vertices: &vertices,
            vertex_count: TRIANGLE_POSITIONS.len() as u32,
            vertex_stride: size_of::<[f32; 3]>() as u64,
            indices: &indices,
            index_count: TRIANGLE_INDICES.len() as u32,
        },
    )
}

/// The fixed camera: 2.5 units in front of the origin, looking at it, 60 degree vertical
/// field of view. The shader needs the *inverse* matrices to turn pixels into rays.
fn camera_push_constants(extent: vk::Extent2D, time: f32) -> TracePushConstants {
    // Right-handed world, Y up, camera looking down -Z (glam's `rh` convention).
    let view = camera::rh::view::look_at_mat4(Vec3::new(0.0, 0.0, 2.5), Vec3::ZERO, Vec3::Y);
    let aspect = extent.width as f32 / extent.height as f32;
    // Projection conventions differ per API. Vulkan's NDC has depth 0..1 and +y pointing
    // *down*; using an OpenGL-style matrix (y up) would render the image upside down.
    let proj = camera::rh::proj::vulkan::perspective(60f32.to_radians(), aspect, 0.1, 100.0);
    TracePushConstants {
        inv_view: view.inverse(),
        inv_proj: proj.inverse(),
        time,
    }
}

/// Transition the storage image to GENERAL (the layout storage images need) before the
/// compute shader writes it.
fn record_to_general(device: &ash::Device, cmd: vk::CommandBuffer, image: vk::Image) {
    // Old layout UNDEFINED: we overwrite every pixel, so last frame's contents may be
    // discarded. The previous frame's blit/copy *read* this image, and we are about to
    // *write* it (write-after-read): an execution dependency on those transfer stages is
    // enough, no memory access needs to be made visible (src access NONE).
    let barrier = [vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
        .src_access_mask(vk::AccessFlags2::NONE)
        .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
        .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::GENERAL)
        .image(image)
        .subresource_range(color_subresource_range())];
    // SAFETY: `cmd` is recording; the image is alive for the whole submission.
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&barrier),
        );
    }
}

/// Blit the finished storage image into the swapchain image and prepare that for
/// presenting. With `readback`, also copy the storage image's raw pixels into it.
fn record_blit_to_swapchain(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    storage: &Image,
    swap_image: vk::Image,
    readback: Option<&Buffer>,
) {
    let extent = storage.extent;
    let to_transfer = [
        // Storage image: compute shader writes must be finished and visible to the
        // transfer reads (read-after-write).
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .image(storage.image)
            .subresource_range(color_subresource_range()),
        // Swapchain image: UNDEFINED (we overwrite it all) -> TRANSFER_DST. The src stage
        // is the stage our submit waits `image_available` at (BLIT), which chains this
        // transition after the semaphore wait, i.e. after the image is really free.
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::BLIT)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::BLIT)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(swap_image)
            .subresource_range(color_subresource_range()),
    ];

    let layers = vk::ImageSubresourceLayers::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .mip_level(0)
        .base_array_layer(0)
        .layer_count(1);
    let corner = vk::Offset3D {
        x: i32::try_from(extent.width).unwrap_or(i32::MAX),
        y: i32::try_from(extent.height).unwrap_or(i32::MAX),
        z: 1,
    };
    // A blit (unlike a plain copy) converts between formats: RGBA16F linear in, the
    // swapchain's 8-bit sRGB out (the hardware applies the sRGB encoding). Same size on
    // both sides, so no scaling happens and NEAREST filtering is exact.
    let blit = [vk::ImageBlit::default()
        .src_subresource(layers)
        .src_offsets([vk::Offset3D::default(), corner])
        .dst_subresource(layers)
        .dst_offsets([vk::Offset3D::default(), corner])];

    // Swapchain image: blit writes done -> PRESENT_SRC. Presentation is synchronized by the
    // `render_finished` semaphore, so nothing later in this queue waits: dst is NONE.
    let to_present = [vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::BLIT)
        .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::NONE)
        .dst_access_mask(vk::AccessFlags2::NONE)
        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
        .image(swap_image)
        .subresource_range(color_subresource_range())];

    // SAFETY: `cmd` is recording; both images (and `readback`) stay alive until the
    // submission completes; layouts match the barriers recorded just before each use.
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&to_transfer),
        );
        device.cmd_blit_image(
            cmd,
            storage.image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            swap_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &blit,
            vk::Filter::NEAREST,
        );

        if let Some(buffer) = readback {
            // Raw copy of the RGBA16F pixels, rows tightly packed (row length 0 = width).
            let region = [vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(layers)
                .image_extent(vk::Extent3D {
                    width: extent.width,
                    height: extent.height,
                    depth: 1,
                })];
            device.cmd_copy_image_to_buffer(
                cmd,
                storage.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer.buffer,
                &region,
            );
            // Make the copy's writes visible to the CPU once the fence is signalled.
            let to_host = [vk::BufferMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                .dst_access_mask(vk::AccessFlags2::HOST_READ)
                .buffer(buffer.buffer)
                .offset(0)
                .size(vk::WHOLE_SIZE)];
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().buffer_memory_barriers(&to_host),
            );
        }

        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&to_present),
        );
    }
}
