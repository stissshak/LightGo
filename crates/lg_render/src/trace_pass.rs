//! The ray tracing compute pass: pipeline, descriptor sets and push constants for
//! `shaders/rt_scene.comp`.
//!
//! How a shader gets at its resources in Vulkan:
//! - A **descriptor** is a small record pointing at one resource (an image, a buffer, an
//!   acceleration structure). Descriptors are grouped into **descriptor sets**.
//! - A **descriptor set layout** is the "type" of a set: binding 0 is an AS, binding 1 is a
//!   storage image... It must match the `layout(set = 0, binding = N)` lines in the shader.
//! - Sets are allocated from a **descriptor pool**, then *written* to point at resources,
//!   and *bound* in a command buffer before dispatching.
//! - A **pipeline layout** = all set layouts + push constant ranges a pipeline uses.
//! - A **compute pipeline** = the compiled shader + its layout. Creating it is when the
//!   driver turns SPIR-V into GPU machine code, so it is done once at startup.
//!
//! One descriptor set per frame in flight: each frame binds its own TLAS and instance-data
//! buffer (see `dynamic::FrameInstances`), and a set must not be rewritten while a
//! submitted frame may still read it. Set 1 is the bindless texture array
//! (`textures.rs`), set 2 the G-buffer the pass writes (`denoise/pass.rs`).
//!
//! The DDGI passes (`gi/`, docs/learn/20) share this pipeline layout and these sets: the
//! probe trace shades its hits with the very same scene code, and set 0's bindings 6-12
//! hold the probe volume (`gi_common.glsl`), which the shading reads.
//!
//! **Without ray tracing** (docs/learn/32) binding 0 does not exist, and of all the pipelines
//! only one is created: `raster_shade.comp`, the ray-free build of the raster path's shading.
//! The GI bindings stay (their descriptors are ordinary images and buffers): the shading
//! still asks the probes, and with GI off the answer is "no light from here, use the
//! ambient fallback".

use anyhow::{Context, Result};
use ash::vk;
use lg_math::Mat4;

use crate::vulkan::device::Device;
use crate::vulkan::shader;

/// Format of the renderer's output image (written by the denoiser's composite pass, then
/// blitted to the swapchain).
///
/// 16-bit float RGBA because (1) we compute *linear* light, and 8 bits per channel in
/// linear space visibly bands in dark areas; (2) it can hold values above 1.0, which the
/// later HDR pipeline (accumulation, tonemapping) needs; (3) every desktop GPU supports it
/// as a storage image. We cannot write the swapchain image directly from compute: its
/// sRGB format does not support storage, so we blit (which converts the format) instead.
pub const STORAGE_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;

/// Workgroup size; must match `local_size_x/y` in the shader.
const GROUP_SIZE: u32 = 8;

/// Push constant block, laid out exactly like the GLSL `PushConstants` block
/// (std430 rules: mat4 = 64 bytes; uvec2 = 8 bytes on an 8-byte boundary; float = 4):
///
/// | offset | field     |
/// |--------|-----------|
/// | 0      | inv_view  |
/// | 64     | inv_proj  |
/// | 128    | prev_view_proj (last frame's world -> clip: motion vectors) |
/// | 192    | render_size (uvec2: the traced rectangle, top-left of the image) |
/// | 200    | time      |
/// | 204    | pixel_spread (radians one pixel spans: the ray cone spread, see `pbr.rs`) |
/// | 208    | parity (which copy of the double-buffered G-buffer images to write) |
/// | 212    | lod_bias (added to every texture LOD; negative with TAA) |
/// | 216    | jitter (vec2: TAA sub-pixel offset of the primary rays, render pixels) |
/// | 224    | gradient_offset (vec2: last frame's jitter - this frame's, gradient pass only) |
/// | 232    | gradient_mode (1: the A-SVGF temporal gradient pass, one invocation per 3x3) |
/// | 236    | reflection_cutoff (ray traced reflections below this roughness; 0 = off) |
/// | 240    | instances_address (uvec2: raster path's TLAS instance array) |
/// | 248    | reflection_bias (GGX sample bias toward the mirror direction, docs/learn/19) |
/// | 252    | reflected_highlights (1: lights' highlights on surfaces seen in a reflection) |
///
/// The block is full: 256 bytes is the most every RT-capable GPU offers.
///
/// Lighting (sun, lights, sky, exposure) used to live here too; it moved into the
/// lighting buffer (binding 5, see `lights.rs`), which has room for hundreds of lights.
pub struct TracePushConstants {
    pub inv_view: Mat4,
    pub inv_proj: Mat4,
    /// Last frame's view-projection matrix (this frame's after a history reset).
    pub prev_view_proj: Mat4,
    /// Width and height in pixels of the region to trace, starting at the image's top-left
    /// corner. Normally the whole image; smaller when the frame is shown in a sub-rectangle
    /// of the window (the editor viewport), so we trace only the pixels that are shown.
    pub render_size: [u32; 2],
    pub time: f32,
    /// Angle in radians one pixel spans (`pbr::pixel_spread_angle`): how fast a primary
    /// ray's cone widens, for texture LOD.
    pub pixel_spread: f32,
    /// Index (0/1) of this frame's G-buffer copies (`denoise::history::History`).
    pub parity: u32,
    /// Added to every texture level of detail (mip level). Negative = sharper textures;
    /// the TAA uses it (see `docs/learn/15`, "Texture LOD bias").
    pub lod_bias: f32,
    /// The sub-pixel offset `inv_proj` applies to the rays (zero without TAA). The shader
    /// subtracts it from the motion vectors, so they hold the scene's motion only.
    pub jitter: [f32; 2],
    /// Gradient pass only: last frame's jitter minus this frame's (render pixels). The
    /// re-shaded sample must be *the same surface point* as last frame's, or the
    /// sub-pixel move alone (normal maps, texture detail, shadow edges) reads as a
    /// lighting change: with TAA every pixel would look "changed". Shifting the ray by
    /// this puts it where last frame's ray of that pixel went (exact for a still camera).
    pub gradient_offset: [f32; 2],
    /// 1: run as the A-SVGF temporal gradient pass instead of the normal trace: one
    /// invocation per 3x3 stratum, re-shading one pixel with last frame's random numbers
    /// (docs/learn/14, "Temporal gradients"). 0: the normal trace.
    pub gradient_mode: u32,
    /// Ray traced reflections (docs/learn/19): surfaces with a roughness below this trace
    /// one reflection ray per pixel (blended to the sky approximation over the last 0.1
    /// below it, `pbr::reflection_blend`). 0 = reflections off.
    pub reflection_cutoff: f32,
    /// Raster primary path only (`hybrid_shade.comp`): GPU address of this frame's TLAS
    /// instance array, where the shading pass finds the transform and mesh of the
    /// instance id the visibility buffer names (0 in the ray traced path).
    pub instances_address: u64,
    /// Reflection rays (docs/learn/19, "Round 2"): how far the GGX sample is pulled
    /// toward the mirror direction, 0 = the true lobe, 1 = always the mirror direction
    /// (Stachowiak 2015's "BRDF bias"). Trades a slightly sharper reflection for much less
    /// noise.
    pub reflection_bias: f32,
    /// 1: reflection rays of the image also shade the lights' highlights on what they hit;
    /// 0: diffuse and ambient light only, which is much less noisy (docs/learn/19,
    /// "Highlights inside reflections"). GI probe rays never shade them.
    pub reflected_highlights: u32,
}

impl TracePushConstants {
    /// Size in bytes: three 4x4 float matrices, a uvec2, two floats, a uint, a float and
    /// a vec2 (8-byte aligned: it lands at 216 right after `lod_bias`), a vec2, a uint,
    /// a float (the reflection cutoff, in what was the padding before the 8-byte aligned
    /// uvec2), a uvec2 (the address, at 240), the reflection bias and a uint (reflected
    /// highlights): 256 in all, the most every ray tracing GPU offers.
    pub(crate) const SIZE: u32 = 3 * 64 + 2 * 4 + 2 * 4 + 4 + 4 + 2 * 4 + 2 * 4 + 4 + 4 + 8 + 4 + 4;

    /// Serialize in the shader's layout. Built field by field rather than by casting the
    /// struct to bytes, so no `unsafe` (and no padding surprises) are involved.
    fn to_bytes(&self) -> Vec<u8> {
        self.inv_view
            .to_cols_array() // column-major, which is also GLSL's default for mat4
            .iter()
            .chain(self.inv_proj.to_cols_array().iter())
            .chain(self.prev_view_proj.to_cols_array().iter())
            .flat_map(|f| f.to_ne_bytes())
            .chain(self.render_size.iter().flat_map(|u| u.to_ne_bytes()))
            .chain(self.time.to_ne_bytes())
            .chain(self.pixel_spread.to_ne_bytes())
            .chain(self.parity.to_ne_bytes())
            .chain(self.lod_bias.to_ne_bytes())
            .chain(self.jitter.iter().flat_map(|f| f.to_ne_bytes()))
            .chain(self.gradient_offset.iter().flat_map(|f| f.to_ne_bytes()))
            .chain(self.gradient_mode.to_ne_bytes())
            .chain(self.reflection_cutoff.to_ne_bytes())
            // uvec2 (low, high) = a little-endian u64 on every GPU we run on.
            .chain((self.instances_address as u32).to_ne_bytes())
            .chain(((self.instances_address >> 32) as u32).to_ne_bytes())
            .chain(self.reflection_bias.to_ne_bytes())
            .chain(self.reflected_highlights.to_ne_bytes())
            .collect()
    }
}

/// What every descriptor set points at. Rewritten when any of them is replaced (new
/// scene or new dynamic mesh -> new tables).
pub struct TraceResources {
    /// Mesh-info table (storage buffer, binding 2). Materials are reached through it by
    /// address, textures through set 1 (`textures.rs`).
    pub mesh_infos: vk::Buffer,
    /// The DDGI atlases (bindings 7 + 11, 8 + 12: sampled and storage views of the same
    /// images, GENERAL layout), probe data (9) and ray results (10). See `gi/pass.rs`.
    pub gi_irradiance: vk::ImageView,
    pub gi_distance: vk::ImageView,
    pub gi_probes: vk::Buffer,
    pub gi_rays: vk::Buffer,
    /// The reflection rays' spatiotemporal blue noise (binding 13, `blue_noise.rs`).
    pub blue_noise: vk::Buffer,
}

/// What only one frame's descriptor set points at.
#[derive(Clone, Copy)]
pub struct FrameBindings {
    /// This frame's TLAS (binding 0; `None` without ray tracing, like the binding).
    pub tlas: Option<vk::AccelerationStructureKHR>,
    /// This frame's per-instance data, indexed by instance id (binding 4).
    pub instance_data: vk::Buffer,
    /// This frame's lights and environment (binding 5, see `lights.rs`).
    pub lights: vk::Buffer,
    /// This frame's DDGI parameters (binding 6, a uniform buffer, see `gi/pass.rs`).
    pub gi_params: vk::Buffer,
}

/// The DDGI compute passes (`gi/mod.rs` has the overview).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiPass {
    /// `gi_trace.comp`: x = ray, y = probe of the batch (8 x 8 groups).
    Trace,
    /// `gi_update_irradiance.comp`: one 8 x 8 group per probe.
    UpdateIrradiance,
    /// `gi_update_distance.comp`: one 8 x 8 group per probe.
    UpdateDistance,
    /// `gi_probe_state.comp`: one invocation per probe (64 per group).
    ProbeState,
}

pub struct TracePass {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    /// `rt_scene.comp` (null without ray tracing).
    pipeline: vk::Pipeline,
    /// The same shading with raster primary visibility (`hybrid_shade.comp`, or without ray
    /// tracing `raster_shade.comp`); same layout.
    hybrid_pipeline: vk::Pipeline,
    /// The DDGI passes, same layout (index = `GiPass as usize`; null without ray tracing).
    gi_pipelines: [vk::Pipeline; 4],
    pool: vk::DescriptorPool,
    /// One per frame in flight (freed with the pool).
    sets: Vec<vk::DescriptorSet>,
}

impl TracePass {
    /// `texture_layout`: the bindless texture array's set layout, bound as set 1 (one set
    /// for all frames, see `textures.rs`). `gbuffer_layout`: the G-buffer's, set 2
    /// (`denoise/pass.rs`).
    pub fn new(
        device: &Device,
        frames_in_flight: usize,
        texture_layout: vk::DescriptorSetLayout,
        gbuffer_layout: vk::DescriptorSetLayout,
    ) -> Result<Self> {
        // Vulkan only guarantees 128 bytes of push constants; our block is 256. The GPU
        // selection already asked for them (`device.rs`), but check instead of assuming.
        anyhow::ensure!(
            device.limits.max_push_constants_size >= TracePushConstants::SIZE,
            "GPU offers only {} bytes of push constants, need {}",
            device.limits.max_push_constants_size,
            TracePushConstants::SIZE
        );

        let d = &device.device;
        let binding = |n: u32, ty: vk::DescriptorType| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(n)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            hybrid_pipeline: vk::Pipeline::null(),
            gi_pipelines: [vk::Pipeline::null(); 4],
            pool: vk::DescriptorPool::null(),
            sets: Vec::new(),
        };

        let ray_tracing = device.ray_tracing.is_some();
        let mut bindings = vec![
            // Binding 1 was the output image: the shader now writes the G-buffer (set 2,
            // storage images: read/written with imageLoad/imageStore at integer pixel
            // coordinates, unlike sampled textures, which are filtered).
            // Binding 2: the mesh-info table (read-only storage buffer: std430 layout,
            // indexed with a run-time index). Binding 3 used to be the material table;
            // materials are now reached by address from the mesh info.
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            // Binding 4: per-instance data (tint), indexed by the hit's instance id. Unlike
            // bindings 2-3 it changes every frame, so each frame's set points at its own.
            vk::DescriptorSetLayoutBinding::default()
                .binding(4)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            // Binding 5: lights + environment, rewritten by the CPU every frame (per-frame
            // buffer like binding 4).
            vk::DescriptorSetLayoutBinding::default()
                .binding(5)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            // Bindings 6-12: the DDGI probe volume (gi_common.glsl). 6: per-frame
            // parameters, a *uniform* buffer (small, read by every invocation: the
            // uniform path caches it best); 7, 8: the atlases as sampled images
            // (bilinear lookups, with set 1's sampler); 9, 10: probe data and ray
            // results; 11, 12: the atlases again as storage images (the update passes
            // write them texel by texel).
            binding(6, vk::DescriptorType::UNIFORM_BUFFER),
            binding(7, vk::DescriptorType::SAMPLED_IMAGE),
            binding(8, vk::DescriptorType::SAMPLED_IMAGE),
            binding(9, vk::DescriptorType::STORAGE_BUFFER),
            binding(10, vk::DescriptorType::STORAGE_BUFFER),
            binding(11, vk::DescriptorType::STORAGE_IMAGE),
            binding(12, vk::DescriptorType::STORAGE_IMAGE),
            // Binding 13: the spatiotemporal blue noise texture of the reflection rays
            // (`blue_noise.rs`), as a plain storage buffer of packed bytes: a fixed
            // lookup table indexed by pixel and frame, never filtered, so it needs no
            // image or sampler.
            binding(13, vk::DescriptorType::STORAGE_BUFFER),
        ];
        if ray_tracing {
            // Binding 0: the TLAS. The descriptor type belongs to the ray tracing
            // extension, so a layout may only name it where that is enabled.
            bindings.push(binding(0, vk::DescriptorType::ACCELERATION_STRUCTURE_KHR));
        }
        // SAFETY: valid device and create info. Every handle created below is stored in
        // `this` immediately, so `Drop` cleans up if a later step fails (null handles are
        // ignored by vkDestroy*).
        unsafe {
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;

            let push_ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(TracePushConstants::SIZE)];
            // Set 0: per frame (this pass's own sets); set 1: the texture array; set 2: the
            // G-buffer and lighting outputs.
            let set_layouts = [this.set_layout, texture_layout, gbuffer_layout];
            this.pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_ranges),
                None,
            )?;
        }

        // A shader that *declares* ray queries may not even be loaded on a device without
        // them, whether or not it would run them: hence a build of its own for that case.
        let (hybrid, hybrid_name) = if ray_tracing {
            (shader::HYBRID_SHADE_COMP, "hybrid_shade.comp")
        } else {
            (shader::RASTER_SHADE_COMP, "raster_shade.comp")
        };
        this.hybrid_pipeline = create_compute(d, this.pipeline_layout, hybrid, hybrid_name)?;
        if ray_tracing {
            this.pipeline = create_compute(
                d,
                this.pipeline_layout,
                shader::RT_SCENE_COMP,
                "rt_scene.comp",
            )?;
        }
        let gi_shaders = [
            (shader::GI_TRACE_COMP, "gi_trace.comp"),
            (
                shader::GI_UPDATE_IRRADIANCE_COMP,
                "gi_update_irradiance.comp",
            ),
            (shader::GI_UPDATE_DISTANCE_COMP, "gi_update_distance.comp"),
            (shader::GI_PROBE_STATE_COMP, "gi_probe_state.comp"),
        ];
        // Every GI method starts from rays: none of its passes without ray tracing (also
        // those that trace nothing themselves: their inputs would never be written).
        let gi_count = if ray_tracing { gi_shaders.len() } else { 0 };
        for (i, (spirv, name)) in gi_shaders.into_iter().enumerate().take(gi_count) {
            this.gi_pipelines[i] = create_compute(d, this.pipeline_layout, spirv, name)?;
        }

        let count = u32::try_from(frames_in_flight)?;
        let mut pool_sizes = vec![
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(6 * count),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(count),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(2 * count),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(2 * count),
        ];
        if ray_tracing {
            pool_sizes.push(
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
                    .descriptor_count(count),
            );
        }
        let layouts = vec![this.set_layout; frames_in_flight];
        // SAFETY: valid device and create infos; the pool is sized for exactly these sets.
        unsafe {
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(count)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            this.sets = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(this.pool)
                    .set_layouts(&layouts),
            )?;
        }
        Ok(this)
    }

    /// Point frame `frame`'s descriptor set at `res` and `bindings`.
    ///
    /// Must not be called while a submitted frame may still use that set: at startup,
    /// after the device went idle (swapchain recreation, scene loading), or for the frame
    /// slot whose fence the caller just waited on (growing that frame's TLAS).
    pub fn write_set(&self, frame: usize, res: &TraceResources, bindings: FrameBindings) {
        let set = self.sets[frame];
        let whole = |buffer| {
            [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .offset(0)
                .range(vk::WHOLE_SIZE)]
        };
        let mesh_info = whole(res.mesh_infos);
        let instance_info = whole(bindings.instance_data);
        let lights_info = whole(bindings.lights);
        let gi_params_info = whole(bindings.gi_params);
        let gi_probes_info = whole(res.gi_probes);
        let gi_rays_info = whole(res.gi_rays);
        let blue_noise_info = whole(res.blue_noise);
        let image = |view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)]
        };
        let irradiance = image(res.gi_irradiance);
        let distance = image(res.gi_distance);
        let image_write = |binding, ty, info| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(ty)
                .image_info(info)
        };
        let storage = |binding, info| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(info)
        };
        let mut writes = vec![
            storage(2, &mesh_info),
            storage(4, &instance_info),
            storage(5, &lights_info),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(6)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(&gi_params_info),
            image_write(7, vk::DescriptorType::SAMPLED_IMAGE, &irradiance),
            image_write(8, vk::DescriptorType::SAMPLED_IMAGE, &distance),
            storage(9, &gi_probes_info),
            storage(10, &gi_rays_info),
            image_write(11, vk::DescriptorType::STORAGE_IMAGE, &irradiance),
            image_write(12, vk::DescriptorType::STORAGE_IMAGE, &distance),
            storage(13, &blue_noise_info),
        ];
        // AS descriptors are not an image or buffer, so their info goes in an extension
        // struct chained onto the write (and the count must be set explicitly).
        let tlases = bindings.tlas.as_slice();
        let mut as_info = vk::WriteDescriptorSetAccelerationStructureKHR::default()
            .acceleration_structures(tlases);
        if bindings.tlas.is_some() {
            writes.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
                    .descriptor_count(1)
                    .push_next(&mut as_info),
            );
        }
        // SAFETY: the set is not in use by the GPU (see doc comment); the TLAS (written
        // only with ray tracing, when the layout has binding 0) and buffers are valid and
        // outlive every use of the set (the renderer rewrites the set whenever it replaces
        // one of them).
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    /// Record the dispatch: one invocation per pixel of `extent`, using frame `frame`'s set.
    /// The G-buffer images (`gbuffer` set) are always in the GENERAL layout.
    /// `raster_primary`: run `hybrid_shade.comp` (visibility from the raster pass, see
    /// `raster_pass.rs`) instead of `rt_scene.comp`. Always true without ray tracing.
    #[allow(clippy::too_many_arguments)] // all distinct per-dispatch inputs
    pub fn record(
        &self,
        cmd: vk::CommandBuffer,
        frame: usize,
        textures: vk::DescriptorSet,
        gbuffer: vk::DescriptorSet,
        push: &TracePushConstants,
        extent: vk::Extent2D,
        raster_primary: bool,
    ) {
        let bytes = push.to_bytes();
        let pipeline = if raster_primary {
            self.hybrid_pipeline
        } else {
            self.pipeline
        };
        debug_assert_ne!(
            pipeline,
            vk::Pipeline::null(),
            "a ray pass without ray tracing"
        );
        // SAFETY: `cmd` is recording; pipeline (it exists: the renderer never asks for a
        // ray traced one without ray tracing, see `Features`), layout and set are valid and
        // compatible; the push constant bytes match the declared range.
        unsafe {
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.sets[frame], textures, gbuffer],
                &[],
            );
            self.device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
            // Round up: a 1000-pixel-wide image needs 125 groups of 8, a 1001 one 126 (the
            // shader skips the invocations past the edge).
            self.device.cmd_dispatch(
                cmd,
                extent.width.div_ceil(GROUP_SIZE),
                extent.height.div_ceil(GROUP_SIZE),
                1,
            );
        }
    }
}

impl TracePass {
    /// Layout of the per-frame set 0 (the reference path tracer binds the same sets).
    pub fn set_layout(&self) -> vk::DescriptorSetLayout {
        self.set_layout
    }

    /// Frame `frame`'s set 0.
    pub fn set(&self, frame: usize) -> vk::DescriptorSet {
        self.sets[frame]
    }
}

impl TracePass {
    /// Record one DDGI pass over `probes` probes of the batch with `rays` rays each
    /// (`GiPass` says the dispatch shape), using frame `frame`'s set. `push`: the frame's
    /// trace push constants (the probe trace samples textures with its LOD bias).
    #[allow(clippy::too_many_arguments)] // all distinct per-dispatch inputs
    pub fn record_gi(
        &self,
        cmd: vk::CommandBuffer,
        frame: usize,
        textures: vk::DescriptorSet,
        gbuffer: vk::DescriptorSet,
        push: &TracePushConstants,
        pass: GiPass,
        probes: u32,
        rays: u32,
    ) {
        let groups = match pass {
            GiPass::Trace => (rays.div_ceil(GROUP_SIZE), probes.div_ceil(GROUP_SIZE)),
            GiPass::UpdateIrradiance | GiPass::UpdateDistance => (probes, 1),
            GiPass::ProbeState => (probes.div_ceil(64), 1),
        };
        let bytes = push.to_bytes();
        debug_assert_ne!(
            self.gi_pipelines[pass as usize],
            vk::Pipeline::null(),
            "a GI pass without ray tracing"
        );
        // SAFETY: `cmd` is recording; pipeline (GI is off without ray tracing, see
        // `Features`), layout and sets are valid and compatible;
        // the push constant bytes match the declared range.
        unsafe {
            self.device.cmd_bind_pipeline(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.gi_pipelines[pass as usize],
            );
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.sets[frame], textures, gbuffer],
                &[],
            );
            self.device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &bytes,
            );
            self.device.cmd_dispatch(cmd, groups.0, groups.1, 1);
        }
    }
}

impl Drop for TracePass {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. Destroying
        // the pool frees its sets. Null handles (failed construction) are ignored.
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline(self.hybrid_pipeline, None);
            for pipeline in self.gi_pipelines {
                self.device.destroy_pipeline(pipeline, None);
            }
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// One compute pipeline of `spirv` with `layout`.
pub(crate) fn create_compute(
    d: &ash::Device,
    layout: vk::PipelineLayout,
    spirv: &[u8],
    name: &str,
) -> Result<vk::Pipeline> {
    let module = shader::create_module(d, spirv, name)?;
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    let pipeline_info = [vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout)];
    // SAFETY: the module and layout are valid and match the shader's interface.
    let pipelines =
        unsafe { d.create_compute_pipelines(vk::PipelineCache::null(), &pipeline_info, None) };
    // SAFETY: the module is only needed during pipeline creation, which is over.
    unsafe { d.destroy_shader_module(module, None) };
    Ok(pipelines
        .map_err(|(_, err)| err)
        .with_context(|| format!("failed to create the {name} compute pipeline"))?[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_match_glsl_layout() {
        let push = TracePushConstants {
            inv_view: Mat4::IDENTITY,
            inv_proj: Mat4::from_scale(lg_math::Vec3::splat(2.0)),
            prev_view_proj: Mat4::from_scale(lg_math::Vec3::splat(3.0)),
            render_size: [640, 360],
            time: 1.5,
            pixel_spread: 0.25,
            parity: 1,
            lod_bias: -0.5,
            jitter: [0.125, -0.375],
            gradient_offset: [0.25, 0.5],
            gradient_mode: 1,
            reflection_cutoff: 0.6,
            instances_address: 0x1234_5678_9abc_def0,
            reflection_bias: 0.375,
            reflected_highlights: 1,
        };
        let bytes = push.to_bytes();
        assert_eq!(bytes.len(), TracePushConstants::SIZE as usize);
        let float_at =
            |offset: usize| f32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap());
        assert_eq!(float_at(0), 1.0); // inv_view[0][0]
        assert_eq!(float_at(64), 2.0); // inv_proj[0][0]
        assert_eq!(float_at(128), 3.0); // prev_view_proj[0][0]
        let u32_at =
            |offset: usize| u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap());
        assert_eq!((u32_at(192), u32_at(196)), (640, 360)); // render_size
        assert_eq!(float_at(200), 1.5); // time
        assert_eq!(float_at(204), 0.25); // pixel_spread
        assert_eq!(u32_at(208), 1); // parity
        assert_eq!(float_at(212), -0.5); // lod_bias
        assert_eq!((float_at(216), float_at(220)), (0.125, -0.375)); // jitter
        assert_eq!((float_at(224), float_at(228)), (0.25, 0.5)); // gradient_offset
        assert_eq!(u32_at(232), 1); // gradient_mode
        assert_eq!(float_at(236), 0.6); // reflection_cutoff
        // instances_address: uvec2 at 240 (8-byte aligned), low half first.
        assert_eq!((u32_at(240), u32_at(244)), (0x9abc_def0, 0x1234_5678));
        assert_eq!(float_at(248), 0.375); // reflection_bias
        assert_eq!(u32_at(252), 1); // reflected_highlights
    }
}
