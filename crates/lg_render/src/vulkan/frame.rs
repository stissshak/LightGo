//! Per-frame resources for *frames in flight*.
//!
//! The CPU records frame N+1 while the GPU still executes frame N. Anything the GPU may be
//! reading (command buffers, later uniform buffers...) therefore needs one copy per frame in
//! flight, and the CPU must wait before reusing a copy. With 2 frames in flight the CPU is
//! at most one frame ahead: good throughput, bounded input latency.
//!
//! Synchronization primitives used here:
//! - **Fence**: GPU -> CPU signal. The CPU can wait on it ("has the GPU finished frame N?").
//! - **Semaphore** (binary): GPU -> GPU signal between queue operations ("rendering may
//!   start once the swapchain image is acquired"). The CPU never waits on it.

use anyhow::Result;
use ash::vk;

use super::device::Device;

pub const FRAMES_IN_FLIGHT: usize = 2;

pub struct Frame {
    device: ash::Device,
    /// Command buffers are allocated from pools. One pool per frame lets us reset the
    /// whole pool (cheap) once the GPU is done with that frame.
    pub command_pool: vk::CommandPool,
    pub command_buffer: vk::CommandBuffer,
    /// Signalled by `vkAcquireNextImageKHR` when the swapchain image is really free.
    /// Per frame is fine here: the in-flight fence proves the submit that waited on it ran.
    pub image_available: vk::Semaphore,
    /// Signalled when the GPU finishes this frame's submission.
    pub in_flight: vk::Fence,
}

impl Frame {
    pub fn new(device: &Device) -> Result<Self> {
        let d = &device.device;
        let pool_info = vk::CommandPoolCreateInfo::default()
            // TRANSIENT: buffers are short-lived (re-recorded every frame), a driver hint.
            .flags(vk::CommandPoolCreateFlags::TRANSIENT)
            .queue_family_index(device.families.graphics);
        // SAFETY: valid device and create info.
        let command_pool = unsafe { d.create_command_pool(&pool_info, None) }?;
        let mut frame = Self {
            device: d.clone(),
            command_pool,
            command_buffer: vk::CommandBuffer::null(),
            image_available: vk::Semaphore::null(),
            in_flight: vk::Fence::null(),
        };

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            // PRIMARY: submitted directly to a queue (secondary ones are called from primaries).
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool was just created from this device. Destroying the pool in `Drop`
        // frees the buffer. Null handles left in `frame` on error are ignored by vkDestroy*.
        unsafe {
            frame.command_buffer = d.allocate_command_buffers(&alloc_info)?[0];
            frame.image_available =
                d.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
            // Created SIGNALED so the very first wait on it returns immediately.
            frame.in_flight = d.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?;
        }
        Ok(frame)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping frames, so
        // the GPU no longer uses any of these objects. Destroying null handles is a no-op.
        unsafe {
            self.device.destroy_fence(self.in_flight, None);
            self.device.destroy_semaphore(self.image_available, None);
            self.device.destroy_command_pool(self.command_pool, None);
        }
    }
}
