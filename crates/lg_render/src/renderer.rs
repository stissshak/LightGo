//! The public renderer: owns every Vulkan object and draws one frame per call.
//!
//! One frame, in order (see `docs/learn/01-vulkan-basics.md` for the picture):
//! 1. wait for this frame slot's fence (the GPU finished using it 2 frames ago);
//! 2. acquire a swapchain image (GPU signals `image_available` when it is really free);
//! 3. record a command buffer: barrier to a renderable layout, clear, barrier to present;
//! 4. submit: wait `image_available`, signal `render_finished[image]` and the fence;
//! 5. present: wait `render_finished[image]`, then show the image.

use anyhow::{Context, Result};
use ash::vk;
use raw_window_handle::HasDisplayHandle;

use crate::vulkan::device::Device;
use crate::vulkan::frame::{FRAMES_IN_FLIGHT, Frame};
use crate::vulkan::instance::Instance;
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

/// The Vulkan renderer.
pub struct Renderer {
    // DROP ORDER MATTERS: Rust drops fields top to bottom, after `Drop::drop` (which waits
    // for the GPU to go idle). Children must go before their parents:
    // frames & swapchain -> device -> surface -> instance.
    frames: Vec<Frame>,
    swapchain: Option<Swapchain>,
    device: Device,
    surface: Surface,
    instance: Instance,

    options: RendererOptions,
    window_size: (u32, u32),
    /// Which of the `FRAMES_IN_FLIGHT` slots we record next.
    frame_index: usize,
    /// Set when the swapchain no longer matches the window (resize, out of date...).
    needs_recreate: bool,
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
        let frames = (0..FRAMES_IN_FLIGHT)
            .map(|_| Frame::new(&device))
            .collect::<Result<Vec<_>>>()
            .context("failed to create per-frame resources")?;

        let mut renderer = Self {
            frames,
            swapchain: None,
            device,
            surface,
            instance,
            options,
            window_size: window.inner_size(),
            frame_index: 0,
            needs_recreate: true,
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

    /// Render one frame that clears the window to `clear_color` (linear RGBA, 0..1).
    ///
    /// Does nothing while the window is minimized.
    ///
    /// # Errors
    /// Returns an error on unrecoverable Vulkan failures (e.g. device lost).
    pub fn render_frame(&mut self, clear_color: [f32; 4]) -> Result<()> {
        if self.window_size.0 == 0 || self.window_size.1 == 0 {
            return Ok(()); // minimized: nothing to draw into
        }
        if self.needs_recreate || self.swapchain.is_none() {
            self.recreate_swapchain()?;
        }
        let Some(swapchain) = &self.swapchain else {
            return Ok(()); // the surface has zero area right now
        };
        let device = &self.device.device;
        let frame = &self.frames[self.frame_index];

        // 1. Wait until the GPU has finished the last submission that used this slot, so we
        //    may reset and re-record its command buffer.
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
        let image = swapchain.images[image_index as usize];
        let view = swapchain.views[image_index as usize];
        let render_finished = swapchain.render_finished[image_index as usize];

        // Only reset the fence once we know we will submit work that signals it; resetting
        // and then bailing out (e.g. out-of-date) would make the next wait hang forever.
        // SAFETY: the fence is signalled and not in use by any pending submission.
        unsafe { device.reset_fences(&[frame.in_flight]) }?;

        // 3. Record commands.
        // SAFETY: the fence wait guarantees the GPU finished with this pool's buffer.
        unsafe {
            device.reset_command_pool(frame.command_pool, vk::CommandPoolResetFlags::empty())
        }?;
        record_clear(
            device,
            frame.command_buffer,
            image,
            view,
            swapchain.extent,
            clear_color,
        )?;

        // 4. Submit to the graphics queue.
        let wait = [vk::SemaphoreSubmitInfo::default()
            .semaphore(frame.image_available)
            // Only the color writes need to wait for the image; earlier pipeline stages
            // (none in this frame yet, but vertex work later) may start right away.
            .stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)];
        let signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(render_finished)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let command_buffers =
            [vk::CommandBufferSubmitInfo::default().command_buffer(frame.command_buffer)];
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

        self.frame_index = (self.frame_index + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        // The old swapchain's images may still be in use by in-flight frames. Waiting for
        // the whole device is the simplest correct answer; resizes are rare.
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

/// Record the commands that clear `image` to `color` and prepare it for presenting.
fn record_clear(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    view: vk::ImageView,
    extent: vk::Extent2D,
    color: [f32; 4],
) -> Result<()> {
    let begin = vk::CommandBufferBeginInfo::default()
        // We re-record every frame, so tell the driver each recording is submitted once.
        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);

    // Barrier 1: UNDEFINED -> COLOR_ATTACHMENT_OPTIMAL.
    //
    // Images have a *layout*: how the pixels are arranged in memory, optimized for one
    // kind of use (rendering, sampling, presenting...). We must transition explicitly.
    // Old layout UNDEFINED means "I don't care about the previous contents" (we clear
    // anyway), which is cheaper than preserving them.
    //
    // The src stage matches the stage our submit waits `image_available` at, so the
    // transition happens only after the image is truly free (a dependency chain).
    let to_render = vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags2::NONE)
        .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .image(image)
        .subresource_range(color_subresource_range());

    // Barrier 2: COLOR_ATTACHMENT_OPTIMAL -> PRESENT_SRC_KHR, after our color writes. The
    // presentation engine is synchronized by the `render_finished` semaphore, so nothing
    // later in this queue needs to wait: dst stage/access are NONE.
    let to_present = vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::NONE)
        .dst_access_mask(vk::AccessFlags2::NONE)
        .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
        .image(image)
        .subresource_range(color_subresource_range());

    // Dynamic rendering: describe the attachments inline instead of creating a VkRenderPass
    // and VkFramebuffer up front. load_op CLEAR does the actual clear when rendering begins;
    // store_op STORE keeps the result in memory so it can be presented.
    let color_attachment = [vk::RenderingAttachmentInfo::default()
        .image_view(view)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue { float32: color },
        })];
    let rendering = vk::RenderingInfo::default()
        .render_area(vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent,
        })
        .layer_count(1)
        .color_attachments(&color_attachment);

    // SAFETY: `cmd` was reset (pool reset) and is not in use by the GPU; every handle is
    // valid for the duration of recording; the dynamic rendering and synchronization2
    // features are enabled on the device.
    unsafe {
        device.begin_command_buffer(cmd, &begin)?;
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&[to_render]),
        );
        device.cmd_begin_rendering(cmd, &rendering);
        // Draw calls will go here in later milestones.
        device.cmd_end_rendering(cmd);
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().image_memory_barriers(&[to_present]),
        );
        device.end_command_buffer(cmd)?;
    }
    Ok(())
}
