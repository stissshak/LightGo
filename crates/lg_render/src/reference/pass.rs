//! The Vulkan side of the reference path tracer: one compute pipeline
//! (`shaders/reference_pt.comp`), its accumulation image and push constants.
//!
//! **Sets.** The shader shades with the real-time path's own code (`scene_shading.glsl`:
//! materials by buffer address, bindless textures, lights, alpha tests), so it binds the
//! very same descriptor sets as the trace pass: set 0 (TLAS, mesh table, instances,
//! lights, ...; one per frame in flight), set 1 (textures), set 2 (G-buffer and lighting
//! images, where it writes its result for the composite). Set 3 is its own: the
//! accumulation image.
//!
//! **Why a separate RGBA32F image?** The running mean must survive from frame to frame,
//! for thousands of frames. `lit_base` is RGBA16F (10 bits of mantissa): adding the
//! 1000th sample with weight 1/1000 to a 16-bit float would mostly round away. 32-bit
//! floats keep 24 bits. It is also untouched by the real-time passes, so flipping to the
//! real-time image and back at the same spot keeps the samples.
//!
//! **One image, not one per frame in flight**: like the denoiser's images, frames run in
//! submission order on one queue and every frame starts with a barrier on the previous
//! frame's compute writes (`record_frame_start_barrier`), so the read-modify-write of
//! frame N+1 sees frame N's result.

use anyhow::{Context, Result};
use ash::vk;
use lg_math::Mat4;

use crate::trace_pass::create_compute;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{GpuAllocator, Image, one_time_submit};
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// Workgroup size; must match `local_size_x/y` in the shader.
const GROUP_SIZE: u32 = 8;

/// Format of the accumulation image (see the module docs).
pub const ACCUM_FORMAT: vk::Format = vk::Format::R32G32B32A32_SFLOAT;

/// `flags` bit: the "diffuse indirect only" view (`ReferenceSettings`).
pub const FLAG_DIFFUSE_INDIRECT_ONLY: u32 = 1;
/// `flags` bit: no new sample (the sample cap is reached): only copy the mean out.
pub const FLAG_RESOLVE_ONLY: u32 = 2;

/// Push constants of `reference_pt.comp` (`PushConstants` in `scene_shading.glsl` under
/// `REFERENCE_PUSH`), std430:
///
/// | offset | field |
/// |--------|-------|
/// | 0      | inv_view (camera -> world) |
/// | 64     | inv_proj (clip -> camera, *unjittered*: the shader jitters per sample) |
/// | 128    | render_size (uvec2) |
/// | 136    | pixel_spread (radians per pixel: ray cone texture LOD, as real-time) |
/// | 140    | lod_bias (0: no TAA in reference mode) |
/// | 144    | sample_index (samples already accumulated; 0 = start over) |
/// | 148    | max_depth (bounces) |
/// | 152    | flags (`FLAG_*`) |
/// | 156    | parity (which copy of the double-buffered G-buffer images to write) |
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReferencePush {
    pub inv_view: Mat4,
    pub inv_proj: Mat4,
    pub render_size: [u32; 2],
    pub pixel_spread: f32,
    pub lod_bias: f32,
    pub sample_index: u32,
    pub max_depth: u32,
    pub flags: u32,
    pub parity: u32,
}

impl ReferencePush {
    /// Two matrices, a uvec2, two floats, four uints: 160 bytes.
    pub const SIZE: u32 = 2 * 64 + 8 + 2 * 4 + 4 * 4;

    /// Serialize in the shader's layout (field by field, no `unsafe`).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.inv_view
            .to_cols_array()
            .iter()
            .chain(self.inv_proj.to_cols_array().iter())
            .flat_map(|f| f.to_ne_bytes())
            .chain(self.render_size.iter().flat_map(|u| u.to_ne_bytes()))
            .chain(self.pixel_spread.to_ne_bytes())
            .chain(self.lod_bias.to_ne_bytes())
            .chain(self.sample_index.to_ne_bytes())
            .chain(self.max_depth.to_ne_bytes())
            .chain(self.flags.to_ne_bytes())
            .chain(self.parity.to_ne_bytes())
            .collect()
    }
}

pub struct ReferencePass {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    /// Created on first use (most sessions never enable the reference mode: 16 bytes per
    /// pixel is 33 MB at 1080p), dropped when the swapchain is recreated.
    accum: Option<Image>,
}

impl ReferencePass {
    /// `trace_layout`, `texture_layout`, `gbuffer_layout`: sets 0-2, shared with the
    /// trace pass (see the module docs).
    pub fn new(
        device: &Device,
        trace_layout: vk::DescriptorSetLayout,
        texture_layout: vk::DescriptorSetLayout,
        gbuffer_layout: vk::DescriptorSetLayout,
    ) -> Result<Self> {
        anyhow::ensure!(
            device.limits.max_push_constants_size >= ReferencePush::SIZE,
            "GPU offers only {} bytes of push constants, need {}",
            device.limits.max_push_constants_size,
            ReferencePush::SIZE
        );
        let d = &device.device;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            accum: None,
        };
        // Set 3, binding 0: the accumulation image (storage image, imageLoad/imageStore).
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        // SAFETY: valid device and create infos. Every handle is stored in `this` right
        // away, so `Drop` cleans up if a later step fails.
        unsafe {
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let push_ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(ReferencePush::SIZE)];
            let set_layouts = [
                trace_layout,
                texture_layout,
                gbuffer_layout,
                this.set_layout,
            ];
            this.pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )?;
            let pool_sizes = [vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)];
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            let layouts = [this.set_layout];
            this.set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(this.pool)
                    .set_layouts(&layouts),
            )?[0];
        }
        this.pipeline = create_compute(
            d,
            this.pipeline_layout,
            shader::REFERENCE_PT_COMP,
            "reference_pt.comp",
        )?;
        Ok(this)
    }

    /// Whether the accumulation image exists (false at first, and after
    /// [`ReferencePass::drop_image`]): a new one holds no samples.
    #[must_use]
    pub fn has_image(&self) -> bool {
        self.accum.is_some()
    }

    /// Create the accumulation image (`extent`: the swapchain's) if there is none, move
    /// it to GENERAL and point the set at it. Blocks briefly (one small submission).
    /// The set must not be in use: true when there was no image (never bound since
    /// [`ReferencePass::drop_image`], which runs with the device idle).
    pub fn ensure_image(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        extent: vk::Extent2D,
    ) -> Result<()> {
        if self.accum.is_some() {
            return Ok(());
        }
        let image = Image::new_2d(
            device,
            allocator,
            "reference accumulation",
            extent,
            ACCUM_FORMAT,
            vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        one_time_submit(device, |cmd| {
            let d = &device.device;
            // UNDEFINED -> GENERAL, clear (sample 0 ignores the contents anyway, but a
            // defined image is easier to reason about), then visible to compute.
            let to_general = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::NONE)
                .src_access_mask(vk::AccessFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::CLEAR)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(image.image)
                .subresource_range(color_subresource_range())];
            let to_compute = [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::CLEAR)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(
                    vk::AccessFlags2::SHADER_STORAGE_READ | vk::AccessFlags2::SHADER_STORAGE_WRITE,
                )];
            // SAFETY: `cmd` is recording; the image is alive, created with TRANSFER_DST,
            // and in the layouts the barriers say.
            unsafe {
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_general),
                );
                d.cmd_clear_color_image(
                    cmd,
                    image.image,
                    vk::ImageLayout::GENERAL,
                    &vk::ClearColorValue { uint32: [0; 4] },
                    &[color_subresource_range()],
                );
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().memory_barriers(&to_compute),
                );
            }
        })
        .context("failed to initialize the reference accumulation image")?;
        let info = [vk::DescriptorImageInfo::default()
            .image_view(image.view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .image_info(&info)];
        // SAFETY: the set is not in use (see the doc comment); the view outlives every
        // use of the set (it is only dropped with the device idle).
        unsafe { self.device.update_descriptor_sets(&write, &[]) };
        self.accum = Some(image);
        Ok(())
    }

    /// Drop the accumulation image. Only with the device idle (swapchain recreation).
    pub fn drop_image(&mut self) {
        self.accum = None;
    }

    /// Record the dispatch over `extent` pixels. `trace_set`: this frame's set 0.
    pub fn record(
        &self,
        cmd: vk::CommandBuffer,
        sets: [vk::DescriptorSet; 3],
        push: &ReferencePush,
        extent: vk::Extent2D,
    ) {
        let bytes = push.to_bytes();
        // SAFETY: `cmd` is recording; pipeline, layout and sets are valid and compatible
        // (sets 0-2 have the trace pass's layouts, set 3 is ours and points at a live
        // image: `ensure_image` ran first); the push bytes match the declared range.
        unsafe {
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[sets[0], sets[1], sets[2], self.set],
                &[],
            );
            self.device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
            self.device.cmd_dispatch(
                cmd,
                extent.width.div_ceil(GROUP_SIZE),
                extent.height.div_ceil(GROUP_SIZE),
                1,
            );
        }
    }
}

impl Drop for ReferencePass {
    fn drop(&mut self) {
        self.accum = None;
        // SAFETY: the Renderer waits for the device to be idle before dropping. Null
        // handles (failed construction) are ignored.
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_match_glsl_layout() {
        let push = ReferencePush {
            inv_view: Mat4::IDENTITY,
            inv_proj: Mat4::from_scale(lg_math::Vec3::splat(2.0)),
            render_size: [1920, 1080],
            pixel_spread: 0.25,
            lod_bias: -0.5,
            sample_index: 77,
            max_depth: 8,
            flags: FLAG_DIFFUSE_INDIRECT_ONLY | FLAG_RESOLVE_ONLY,
            parity: 1,
        };
        let bytes = push.to_bytes();
        assert_eq!(bytes.len(), ReferencePush::SIZE as usize);
        assert_eq!(ReferencePush::SIZE, 160);
        let f = |o: usize| f32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        let u = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        assert_eq!(f(0), 1.0); // inv_view[0][0]
        assert_eq!(f(64), 2.0); // inv_proj[0][0]
        assert_eq!((u(128), u(132)), (1920, 1080));
        assert_eq!(f(136), 0.25);
        assert_eq!(f(140), -0.5);
        assert_eq!(u(144), 77);
        assert_eq!(u(148), 8);
        assert_eq!(u(152), 3);
        assert_eq!(u(156), 1);
    }
}
