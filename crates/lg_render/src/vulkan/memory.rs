//! GPU memory: the allocator plus our RAII [`Buffer`] and [`Image`] types.
//!
//! In Vulkan, creating a buffer or image does **not** give it any memory. You create the
//! object, ask the driver what memory it needs (`vkGet*MemoryRequirements`: size,
//! alignment, which *memory types* are allowed), allocate `VkDeviceMemory`, and *bind* it.
//!
//! Calling `vkAllocateMemory` once per buffer does not scale: drivers allow only a few
//! thousand allocations in total (`maxMemoryAllocationCount`, often 4096) and each call is
//! slow. Real engines allocate big blocks (256 MiB here) and hand out pieces of them. The
//! [`gpu_allocator`] crate does exactly that; we wrap it so the rest of the engine only sees
//! "give me a buffer of N bytes for usage X, living in place Y".
//!
//! *Where* memory lives is chosen with [`MemoryLocation`]:
//! - `GpuOnly`: VRAM. Fastest for the GPU, invisible to the CPU (fill it with a staging
//!   copy, see [`Buffer::new_with_data`]).
//! - `CpuToGpu`: CPU-writable, GPU-readable (mapped pointer). For data rewritten every
//!   frame, like the TLAS instance list.
//! - `GpuToCpu`: GPU-writable, CPU-readable. For readbacks such as screenshots.

use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use ash::vk;
pub use gpu_allocator::MemoryLocation;
use gpu_allocator::vulkan::{
    Allocation, AllocationCreateDesc, AllocationScheme, Allocator, AllocatorCreateDesc,
};

use super::device::Device;
use super::instance::Instance;
use super::swapchain::color_subresource_range;

/// Shared handle to the one memory allocator of the renderer.
///
/// Every [`Buffer`] / [`Image`] keeps a clone so it can free its memory in `Drop`. The
/// allocator itself (and its big `VkDeviceMemory` blocks) is destroyed when the last clone
/// goes away, which the `Renderer` field order arranges to happen before the device dies.
#[derive(Clone)]
pub struct GpuAllocator(Arc<Mutex<Allocator>>);

impl GpuAllocator {
    pub fn new(instance: &Instance, device: &Device) -> Result<Self> {
        let allocator = Allocator::new(&AllocatorCreateDesc {
            instance: instance.instance.clone(),
            device: device.device.clone(),
            physical_device: device.physical,
            debug_settings: gpu_allocator::AllocatorDebugSettings::default(),
            // Allocate memory with VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT, so buffers placed
            // in it may ask for their GPU address (`vkGetBufferDeviceAddress`). Acceleration
            // structures are built from, and stored in, buffers referenced by address.
            buffer_device_address: true,
            allocation_sizes: gpu_allocator::AllocationSizes::default(),
        })
        .context("failed to create the GPU memory allocator")?;
        Ok(Self(Arc::new(Mutex::new(allocator))))
    }

    fn lock(&self) -> MutexGuard<'_, Allocator> {
        // A poisoned mutex means another thread panicked mid-allocation; the allocator's
        // bookkeeping is still usable for freeing, so we carry on rather than panic again.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn allocate(
        &self,
        name: &str,
        requirements: vk::MemoryRequirements,
        location: MemoryLocation,
        linear: bool,
    ) -> Result<Allocation> {
        self.lock()
            .allocate(&AllocationCreateDesc {
                name,
                requirements,
                location,
                // Buffers are "linear" (plain bytes); optimal-tiling images are not. The
                // allocator keeps the two apart to respect `bufferImageGranularity`.
                linear,
                allocation_scheme: AllocationScheme::GpuAllocatorManaged,
            })
            .with_context(|| format!("failed to allocate GPU memory for '{name}'"))
    }

    fn free(&self, allocation: Allocation) {
        if let Err(err) = self.lock().free(allocation) {
            log::error!("failed to free GPU memory: {err}");
        }
    }
}

/// A `VkBuffer` plus the memory bound to it. Destroyed (and its memory freed) on drop.
pub struct Buffer {
    device: ash::Device,
    allocator: GpuAllocator,
    allocation: Option<Allocation>,
    pub buffer: vk::Buffer,
    /// The buffer's address in GPU virtual memory, if it was created with
    /// `SHADER_DEVICE_ADDRESS` usage (0 otherwise). Acceleration structure builds take raw
    /// addresses instead of buffer handles, like pointers in C.
    pub device_address: vk::DeviceAddress,
}

impl Buffer {
    /// Create an uninitialized buffer of `size` bytes.
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
        location: MemoryLocation,
    ) -> Result<Self> {
        let d = &device.device;
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            // Only one queue family touches it: no need for concurrent sharing.
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: valid device and create info.
        let buffer = unsafe { d.create_buffer(&info, None) }
            .with_context(|| format!("vkCreateBuffer failed for '{name}'"))?;
        // Build `self` right away so that `Drop` destroys the buffer if a later step fails.
        let mut this = Self {
            device: d.clone(),
            allocator: allocator.clone(),
            allocation: None,
            buffer,
            device_address: 0,
        };

        // SAFETY: `buffer` was just created from this device.
        let requirements = unsafe { d.get_buffer_memory_requirements(buffer) };
        let allocation = allocator.allocate(name, requirements, location, true)?;
        // SAFETY: the allocation satisfies `requirements` (type, size, alignment) and is
        // not bound to anything else; the buffer has no memory bound yet. `Drop` destroys
        // the buffer before freeing the allocation, as `Allocation::memory` requires.
        unsafe { d.bind_buffer_memory(buffer, allocation.memory(), allocation.offset()) }?;
        this.allocation = Some(allocation);

        if usage.contains(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS) {
            // SAFETY: the buffer has SHADER_DEVICE_ADDRESS usage, is bound to memory that
            // was allocated with the DEVICE_ADDRESS flag, and bufferDeviceAddress is on.
            this.device_address = unsafe {
                d.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer))
            };
        }
        Ok(this)
    }

    /// Create a GPU-only buffer holding `data`, uploaded through a temporary staging
    /// buffer. `TRANSFER_DST` is added to `usage` automatically.
    ///
    /// Why staging? `GpuOnly` memory is the fastest for the GPU but the CPU cannot write
    /// to it. So we write into a CPU-visible buffer, and let the GPU copy it over.
    pub fn new_with_data<T: Copy>(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        data: &[T],
        usage: vk::BufferUsageFlags,
    ) -> Result<Self> {
        let size = size_of_val(data) as vk::DeviceSize;
        let mut staging = Self::new(
            device,
            allocator,
            &format!("{name} (staging)"),
            size,
            vk::BufferUsageFlags::TRANSFER_SRC,
            MemoryLocation::CpuToGpu,
        )?;
        staging.write(0, data)?;
        let buffer = Self::new(
            device,
            allocator,
            name,
            size,
            usage | vk::BufferUsageFlags::TRANSFER_DST,
            MemoryLocation::GpuOnly,
        )?;
        one_time_submit(device, |cmd| {
            let region = [vk::BufferCopy::default().size(size)];
            // SAFETY: both buffers are alive until the submission finished (we wait on
            // it below) and the region fits in both.
            unsafe {
                device
                    .device
                    .cmd_copy_buffer(cmd, staging.buffer, buffer.buffer, &region);
            }
        })?;
        // `one_time_submit` waited for the copy, so dropping `staging` here is safe.
        Ok(buffer)
    }

    /// Copy `data` into a host-visible buffer at byte `offset`.
    ///
    /// The caller must make sure the GPU is not using that range right now (e.g. by waiting
    /// on the fence of the frame that last used it). Memory from `gpu-allocator`'s
    /// `CpuToGpu` location is HOST_COHERENT, so no explicit flush is needed, and
    /// `vkQueueSubmit` makes host writes done before it visible to the GPU.
    pub fn write<T: Copy>(&mut self, offset: usize, data: &[T]) -> Result<()> {
        let bytes = size_of_val(data);
        let mapped = self
            .allocation
            .as_mut()
            .and_then(Allocation::mapped_slice_mut)
            .context("buffer is not host-visible (mapped)")?;
        anyhow::ensure!(
            offset + bytes <= mapped.len(),
            "write of {bytes} bytes at offset {offset} overflows a {}-byte buffer",
            mapped.len()
        );
        // SAFETY: the destination range was bounds-checked above and is exclusively
        // borrowed through `mapped`; the source is `bytes` readable bytes. A byte-wise copy
        // of a `Copy` type is a valid way to move plain data (padding bytes included) and
        // has no alignment requirement.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr().cast::<u8>(),
                mapped.as_mut_ptr().add(offset),
                bytes,
            );
        }
        Ok(())
    }

    /// The mapped contents of a host-visible buffer (`None` for `GpuOnly` memory).
    pub fn mapped(&self) -> Option<&[u8]> {
        self.allocation.as_ref().and_then(Allocation::mapped_slice)
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: owners only drop buffers once the GPU no longer uses them (after a fence
        // wait or vkDeviceWaitIdle). The buffer is destroyed before its memory is freed.
        unsafe { self.device.destroy_buffer(self.buffer, None) };
        if let Some(allocation) = self.allocation.take() {
            self.allocator.free(allocation);
        }
    }
}

/// A 2D `VkImage` (one or more mip levels) with one view of all of them and its memory.
/// Destroyed on drop.
pub struct Image {
    device: ash::Device,
    allocator: GpuAllocator,
    allocation: Option<Allocation>,
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub extent: vk::Extent2D,
}

impl Image {
    /// Create a GPU-only 2D color image with `OPTIMAL` tiling (the GPU's own pixel
    /// arrangement, much faster than row-by-row `LINEAR`) and a single mip level.
    pub fn new_2d(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        extent: vk::Extent2D,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self> {
        Self::new_2d_mipped(device, allocator, name, extent, format, 1, usage)
    }

    /// Like [`Image::new_2d`], for a non-color image (`aspect`: e.g. DEPTH for a depth
    /// buffer; the view must name the aspect it shows).
    pub fn new_2d_aspect(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        extent: vk::Extent2D,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
    ) -> Result<Self> {
        Self::create(device, allocator, name, extent, format, 1, usage, aspect)
    }

    /// Like [`Image::new_2d`] with `mip_levels` levels (a texture's mip chain: each level
    /// half the size of the previous one, down to 1 x 1). The view covers every level.
    pub fn new_2d_mipped(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        extent: vk::Extent2D,
        format: vk::Format,
        mip_levels: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self> {
        Self::create(
            device,
            allocator,
            name,
            extent,
            format,
            mip_levels,
            usage,
            vk::ImageAspectFlags::COLOR,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        extent: vk::Extent2D,
        format: vk::Format,
        mip_levels: u32,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
    ) -> Result<Self> {
        let d = &device.device;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: 1,
            })
            .mip_levels(mip_levels)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            // Images must start UNDEFINED or PREINITIALIZED; we transition with barriers.
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: valid device and create info (format support is checked by the caller).
        let image = unsafe { d.create_image(&info, None) }
            .with_context(|| format!("vkCreateImage failed for '{name}'"))?;
        let mut this = Self {
            device: d.clone(),
            allocator: allocator.clone(),
            allocation: None,
            image,
            view: vk::ImageView::null(),
            extent,
        };

        // SAFETY: `image` was just created from this device.
        let requirements = unsafe { d.get_image_memory_requirements(image) };
        let allocation = allocator.allocate(name, requirements, MemoryLocation::GpuOnly, false)?;
        // SAFETY: the allocation satisfies the image's requirements and is unused. `Drop`
        // destroys the image before freeing the allocation, as `Allocation::memory` requires.
        unsafe { d.bind_image_memory(image, allocation.memory(), allocation.offset()) }?;
        this.allocation = Some(allocation);

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(
                color_subresource_range()
                    .aspect_mask(aspect)
                    .level_count(mip_levels),
            );
        // SAFETY: the image is bound to memory; the view is destroyed before it in `Drop`.
        this.view = unsafe { d.create_image_view(&view_info, None) }?;
        Ok(this)
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: owners drop images only when the GPU is done with them. View first, then
        // the image, then its memory. Destroying a null view is a no-op.
        unsafe {
            self.device.destroy_image_view(self.view, None);
            self.device.destroy_image(self.image, None);
        }
        if let Some(allocation) = self.allocation.take() {
            self.allocator.free(allocation);
        }
    }
}

/// Record commands with `record`, submit them on the graphics queue and wait until the GPU
/// has executed them.
///
/// For one-off setup work (uploads, building the BLAS). It blocks the CPU and creates a
/// throwaway command pool and fence each time, which is fine at load time but must never
/// be used per frame.
pub fn one_time_submit(device: &Device, record: impl FnOnce(vk::CommandBuffer)) -> Result<()> {
    let d = &device.device;
    let pool_info = vk::CommandPoolCreateInfo::default()
        .flags(vk::CommandPoolCreateFlags::TRANSIENT)
        .queue_family_index(device.families.graphics);
    // SAFETY: valid device and create info.
    let pool = unsafe { d.create_command_pool(&pool_info, None) }?;
    // SAFETY: valid device, default create info.
    let fence = match unsafe { d.create_fence(&vk::FenceCreateInfo::default(), None) } {
        Ok(fence) => fence,
        Err(err) => {
            // SAFETY: the pool has no command buffers in use.
            unsafe { d.destroy_command_pool(pool, None) };
            return Err(err.into());
        }
    };

    let result = (|| -> Result<()> {
        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool belongs to this device.
        let cmd = unsafe { d.allocate_command_buffers(&alloc_info) }?[0];
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: freshly allocated command buffer, recorded once.
        unsafe { d.begin_command_buffer(cmd, &begin) }?;
        record(cmd);
        // SAFETY: the command buffer is in the recording state.
        unsafe { d.end_command_buffer(cmd) }?;

        let cmds = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&cmds);
        // SAFETY: the command buffer is fully recorded; the fence is unsignalled. Only the
        // render thread submits to this queue.
        unsafe {
            d.queue_submit2(device.graphics_queue, &[submit], fence)?;
            d.wait_for_fences(&[fence], true, u64::MAX)?;
        }
        Ok(())
    })();

    // SAFETY: either the fence wait above proved the GPU finished, or the submit never
    // happened; in both cases neither object is in use.
    unsafe {
        d.destroy_fence(fence, None);
        d.destroy_command_pool(pool, None);
    }
    result.context("one-time GPU submission failed")
}

/// Round `value` up to the next multiple of `alignment` (a power of two, or 0/1 for none).
#[must_use]
pub fn align_up(value: u64, alignment: u64) -> u64 {
    if alignment <= 1 {
        return value;
    }
    value.div_ceil(alignment) * alignment
}

#[cfg(test)]
mod tests {
    use super::align_up;

    #[test]
    fn align_up_rounds_to_multiples() {
        assert_eq!(align_up(0, 128), 0);
        assert_eq!(align_up(1, 128), 128);
        assert_eq!(align_up(128, 128), 128);
        assert_eq!(align_up(129, 128), 256);
        assert_eq!(align_up(77, 1), 77);
        assert_eq!(align_up(77, 0), 77);
    }
}
