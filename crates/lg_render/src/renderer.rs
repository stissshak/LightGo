//! The public renderer: owns every Vulkan object and draws one frame per call.
//!
//! Milestone 3 ray traces a loaded scene ([`Renderer::load_scene`]): a compute shader
//! shoots one camera ray per pixel at a top-level acceleration structure (TLAS) holding
//! one instance per scene node, shades hits with a sun (plus a shadow ray) and a sky
//! ambient term, and tonemaps. The caller supplies the camera every frame
//! ([`FrameParams`]). See `docs/learn/03-ray-tracing-basics.md` and
//! `docs/learn/05-scenes-and-shadows.md`.
//!
//! One frame, in order (see `docs/learn/01-vulkan-basics.md` for the basic picture):
//! 1. wait for this frame slot's fence (the GPU finished using it 2 frames ago);
//! 2. acquire a swapchain image (GPU signals `image_available` when it is really free);
//! 3. record a command buffer:
//!    a. write this frame's TLAS instance list (the scene's instances) and rebuild the TLAS,
//!    then barrier: AS build writes -> compute shader AS reads;
//!    b. storage image -> GENERAL, dispatch the ray query compute shader into it;
//!    c. storage image -> TRANSFER_SRC, swapchain image -> TRANSFER_DST, blit (converts
//!    RGBA16F linear to the swapchain's sRGB format), optionally copy to a screenshot
//!    buffer, then swapchain image -> PRESENT_SRC;
//! 4. submit: wait `image_available` (only at the blit stage, so the ray tracing work can
//!    start before the image is free), signal `render_finished[image]` and the fence;
//! 5. present: wait `render_finished[image]`, then show the image.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::SceneAsset;
use lg_math::{Mat4, Transform, Vec3, camera};
use raw_window_handle::HasDisplayHandle;

use crate::scene::GpuScene;
use crate::screenshot;
use crate::trace_pass::{STORAGE_FORMAT, TracePass, TracePushConstants, TraceResources};
use crate::vulkan::accel::FrameTlas;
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

/// How long [`Renderer::render_frame`] spent *blocked* (CPU waiting, not working), summed
/// over the frames since the last [`Renderer::take_wait_stats`] call.
///
/// Why measure this: with FIFO (vsync) the frame rate is set by whoever we wait for. A long
/// `fence` wait means the GPU is the bottleneck (our ray tracing is too slow). A long
/// `acquire` wait means the *presentation engine* is holding the swapchain images: normal
/// vsync pacing, or the compositor throttling a window nobody can see (on Wayland, a hidden
/// window or a locked screen gets a slow fallback rate, about 20 Hz on KWin). A long
/// `present` wait is the same story on platforms that block in present instead (X11).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitStats {
    /// Frames rendered (acquired and presented) in this period.
    pub frames: u32,
    /// Waiting for the GPU to finish the frame slot (`vkWaitForFences`).
    pub fence: Duration,
    /// Waiting for a free swapchain image (`vkAcquireNextImageKHR`).
    pub acquire: Duration,
    /// Inside `vkQueuePresentKHR`.
    pub present: Duration,
}

/// What to draw this frame: where the camera is and how wide it sees.
///
/// Conventions (shared with `lg_engine`): meters, +Y up, the camera looks down its local
/// -Z axis (so a yaw of 0 looks toward -Z), +X is to its right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameParams {
    /// World-space camera position and orientation. Scale is ignored.
    pub camera_transform: Transform,
    /// Vertical field of view in radians.
    pub fov_y: f32,
    /// Seconds since start. Only for visual effects, never gameplay.
    pub time: f32,
}

/// TLAS capacity before any scene is loaded; `load_scene` grows it as needed.
const INITIAL_MAX_INSTANCES: u32 = 16;
/// Near/far clip distances of the projection, in meters. With ray tracing they only shape
/// the ray directions (no depth buffer precision to worry about); the shader's own ray
/// length decides how far we see.
const Z_NEAR: f32 = 0.05;
const Z_FAR: f32 = 1000.0;
/// Unit vector toward the sun: about 45 degrees up, from the +X/+Z quadrant, so walls cast
/// long diagonal shadows across the floor.
const SUN_DIRECTION: Vec3 = Vec3::new(0.55, 0.70, 0.45);
/// Sun intensity in linear RGB, slightly warm. The units are arbitrary ("what looks right
/// with exposure 1"); they already include Lambert's 1/pi.
const SUN_COLOR: Vec3 = Vec3::new(2.6, 2.45, 2.2);
/// Brightness multiplier before tonemapping (a camera's exposure).
const EXPOSURE: f32 = 0.6;

/// The Vulkan renderer.
pub struct Renderer {
    // DROP ORDER MATTERS: Rust drops fields top to bottom, after `Drop::drop` (which waits
    // for the GPU to go idle). Children must go before their parents: everything holding
    // GPU memory -> allocator -> device -> surface -> instance. TLASes reference the
    // scene's BLASes by address, so they go first.
    trace_pass: TracePass,
    /// Ray traced output, same size as the swapchain. `None` until the first swapchain.
    ///
    /// One image (not one per frame in flight) is enough: all GPU work runs in order on one
    /// queue and the barriers in `render_frame` order "blit of frame N" before "compute of
    /// frame N+1", so the frames never touch it at the same time.
    storage_image: Option<Image>,
    /// One TLAS per frame in flight, indexed by `frame_index` (see `accel::FrameTlas`).
    tlases: Vec<FrameTlas>,
    /// How many instances each of `tlases` can hold.
    tlas_capacity: u32,
    /// The loaded scene (empty until [`Renderer::load_scene`]).
    scene: GpuScene,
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
    /// Blocking time since the last `take_wait_stats` (diagnostics only).
    wait_stats: WaitStats,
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

        let scene = GpuScene::empty(&device, &allocator)?;
        let tlases = create_tlases(&device, &allocator, INITIAL_MAX_INSTANCES)?;
        let trace_pass = TracePass::new(&device, FRAMES_IN_FLIGHT)?;

        let mut renderer = Self {
            trace_pass,
            storage_image: None,
            tlases,
            tlas_capacity: INITIAL_MAX_INSTANCES,
            scene,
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
            wait_stats: WaitStats::default(),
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

    /// Return how long rendering was blocked (and on what) since the previous call, and
    /// start a new period. Call it about once per second next to an FPS counter.
    pub fn take_wait_stats(&mut self) -> WaitStats {
        std::mem::take(&mut self.wait_stats)
    }

    /// Upload `scene` to the GPU (one BLAS per mesh, material and mesh-info tables, one
    /// TLAS instance per node), replacing the previous scene. Blocks until done: call it
    /// at load time, not every frame.
    ///
    /// # Errors
    /// Fails if a GPU allocation or acceleration structure build fails, or if the scene is
    /// malformed (a node pointing at a missing mesh).
    pub fn load_scene(&mut self, scene: &SceneAsset) -> Result<()> {
        // The old scene's buffers and BLASes (and the descriptor sets pointing at them)
        // may be in use by frames in flight. Loading is rare: just wait for the GPU.
        // SAFETY: valid device; no other thread uses it.
        unsafe { self.device.device.device_wait_idle() }?;
        let gpu = GpuScene::upload(&self.device, &self.allocator, scene)?;

        let needed = u32::try_from(gpu.instances.len())?;
        if needed > self.tlas_capacity {
            // Grow with headroom, so a few objects spawning later do not force another
            // reallocation right away.
            let capacity = needed.next_power_of_two();
            self.tlases = create_tlases(&self.device, &self.allocator, capacity)?;
            self.tlas_capacity = capacity;
        }
        // Dropping the old scene is safe: the device is idle and nothing references it once
        // the descriptor sets are rewritten below (TLASes are rebuilt every frame).
        self.scene = gpu;
        self.write_descriptor_sets();
        Ok(())
    }

    /// Render one frame of the loaded scene, seen from `params.camera_transform`.
    ///
    /// Does nothing while the window is minimized.
    ///
    /// # Errors
    /// Returns an error on unrecoverable Vulkan failures (e.g. device lost), or if a
    /// requested screenshot cannot be written.
    pub fn render_frame(&mut self, params: &FrameParams) -> Result<()> {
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
        // Timing uses the wall clock: fine here, it is a render diagnostic, not gameplay.
        let fence_start = Instant::now();
        // SAFETY: the fence belongs to this device.
        unsafe { device.wait_for_fences(&[frame.in_flight], true, u64::MAX) }?;
        let acquire_start = Instant::now();
        self.wait_stats.fence += acquire_start - fence_start;

        // 2. Ask the presentation engine for an image. The call returns an index right away,
        //    but the image may still be on screen: `image_available` is signalled once it
        //    is truly free, and the GPU waits on that before writing to it.
        //    With FIFO on Wayland this call is where vsync *blocks*: the driver waits until
        //    the compositor releases an image (see `WaitStats`).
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
        self.wait_stats.acquire += acquire_start.elapsed();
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

        // 3a. Rebuild this frame's TLAS from the scene's instance list. The scene is static
        // for now, but rebuilding every frame (microseconds for a few hundred instances)
        // keeps the path open for moving objects: just edit the instance transforms.
        self.tlases[self.frame_index].record_build(&self.device, cmd, &self.scene.instances)?;

        // 3b. Trace.
        record_to_general(device, cmd, storage.image);
        let push = frame_push_constants(extent, params);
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
        let present_start = Instant::now();
        // SAFETY: the image was acquired this frame and is transitioned to PRESENT_SRC_KHR
        // by the submitted command buffer.
        let presented = unsafe {
            swapchain
                .loader
                .queue_present(self.device.present_queue, &present)
        };
        self.wait_stats.present += present_start.elapsed();
        self.wait_stats.frames += 1;
        match presented {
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
            self.storage_image = Some(image);
            // Every frame's descriptor set points at the output image: repoint them all
            // (safe: the device is idle).
            self.write_descriptor_sets();
        }
        // Assigning drops the old swapchain (after the new one was created from it).
        self.swapchain = new;
        self.needs_recreate = false;
        Ok(())
    }

    /// Point every descriptor set at the current output image, scene tables and TLASes.
    /// Only call while the device is idle. Without an output image yet (no swapchain), it
    /// does nothing: `recreate_swapchain` calls it again once the image exists.
    fn write_descriptor_sets(&self) {
        let Some(image) = &self.storage_image else {
            return;
        };
        let tlases: Vec<_> = self.tlases.iter().map(|t| t.accel.handle).collect();
        self.trace_pass.write_sets(&TraceResources {
            image_view: image.view,
            mesh_infos: self.scene.mesh_infos.buffer,
            materials: self.scene.materials.buffer,
            tlases: &tlases,
        });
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

/// One TLAS per frame in flight, each able to hold `capacity` instances.
fn create_tlases(
    device: &Device,
    allocator: &GpuAllocator,
    capacity: u32,
) -> Result<Vec<FrameTlas>> {
    (0..FRAMES_IN_FLIGHT)
        .map(|i| FrameTlas::new(device, allocator, &format!("TLAS frame {i}"), capacity))
        .collect::<Result<Vec<_>>>()
        .context("failed to create per-frame TLASes")
}

/// The camera matrices and lighting constants for one frame.
///
/// The shader turns pixels into rays, so it needs the *inverse* matrices: the inverse
/// view matrix is simply the camera's own transform (camera space -> world space).
fn frame_push_constants(extent: vk::Extent2D, params: &FrameParams) -> TracePushConstants {
    let cam = &params.camera_transform;
    // Rotation + translation only: a scaled camera would distort the rays.
    let inv_view = Mat4::from_rotation_translation(cam.rotation.normalize(), cam.translation);
    let aspect = extent.width as f32 / extent.height.max(1) as f32;
    // Projection conventions differ per API. Vulkan's NDC has depth 0..1 and +y pointing
    // *down*; using an OpenGL-style matrix (y up) would render the image upside down.
    let proj = camera::rh::proj::vulkan::perspective(params.fov_y, aspect, Z_NEAR, Z_FAR);
    TracePushConstants {
        inv_view,
        inv_proj: proj.inverse(),
        sun_dir: SUN_DIRECTION.normalize().extend(0.0),
        sun_color: SUN_COLOR.extend(0.0),
        time: params.time,
        exposure: EXPOSURE,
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
