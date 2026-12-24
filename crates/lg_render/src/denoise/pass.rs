//! The Vulkan side of the denoiser: the G-buffer and history images, one descriptor set
//! that points at all of them, four compute pipelines, and the barriers between them.
//!
//! **One descriptor set for everything.** Every image is bound once (binding numbers in
//! `shaders/gbuffer.glsl`). Images that must be compared with last frame's exist twice
//! and are bound as an *array* of 2; the shaders pick "this frame's" copy with a push
//! constant (`cur`, the frame's parity) and last frame's with `1 - cur`. So nothing is
//! rewritten per frame: the set changes only when the images are recreated (resize, with
//! the device idle). The same set is bound by the ray tracing pass (as set 2), which
//! *writes* the G-buffer.
//!
//! **Why not one copy per frame in flight?** All passes of all frames run on one queue,
//! in submission order, and each frame starts with a barrier that waits for the previous
//! frame's compute work. So frame N+1 can never touch an image while frame N still uses
//! it; what needs two copies is only what one frame *reads from the previous one* while
//! writing its own (history ping-pong), not what the CPU is ahead on.
//!
//! **Layouts.** Storage images are accessed in the GENERAL layout. These images are
//! moved to GENERAL (and cleared to zero) once, when created, and never leave it: unlike
//! the output image (blitted every frame), nothing else ever uses them.

use anyhow::{Context, Result};
use ash::vk;
use lg_math::Mat4;

use crate::vulkan::device::Device;
use crate::vulkan::memory::{GpuAllocator, Image, one_time_submit};
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// Workgroup size; must match `local_size_x/y` in the shaders.
const GROUP_SIZE: u32 = 8;

/// Depth (float bits) + octahedral normal: 8 bytes, full-precision depth.
pub const DEPTH_NORMAL_FORMAT: vk::Format = vk::Format::R32G32_UINT;
/// Object id (mesh index + 1).
pub const OBJECT_FORMAT: vk::Format = vk::Format::R32_UINT;
/// Motion (pixels) + previous depth. Half floats are plenty for both: a sub-pixel error
/// at 1000 px of motion does not matter (that history is invalid anyway).
pub const MOTION_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// Albedo + roughness: 8 bits each are what textures hold anyway.
pub const ALBEDO_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
/// Lighting (HDR, linear) and filter images.
pub const LIGHTING_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// Raster visibility buffer: instance id + 1, primitive id (docs/learn/18).
pub const VISIBILITY_FORMAT: vk::Format = vk::Format::R32G32_UINT;
/// Raster depth buffer. 32-bit float with reversed-Z: near = 1, far = 0, so the float's
/// dense exponent range near 0 covers the *far* distances, where a standard depth buffer
/// would run out of precision (docs/learn/18, "Reversed-Z").
pub const RASTER_DEPTH_FORMAT: vk::Format = vk::Format::D32_SFLOAT;
/// Luminance moments: E[l²] needs range and precision (lights can be bright).
pub const MOMENTS_FORMAT: vk::Format = vk::Format::R32G32_SFLOAT;

/// (binding, descriptor count) of the set, see `gbuffer.glsl`.
const BINDINGS: [(u32, u32); 14] = [
    (0, 2),  // gb_depth_normal[2]
    (1, 2),  // gb_object[2]
    (2, 1),  // gb_motion
    (3, 1),  // gb_albedo
    (4, 1),  // lit_diffuse
    (5, 1),  // lit_specular
    (6, 1),  // lit_base
    (7, 2),  // hist_moments[2]
    (8, 4),  // filter_img[4]: diffuse history x2, ping, pong
    (9, 2),  // hist_specular[2]
    (10, 1), // final_output
    (11, 1), // gb_visibility (raster primary path)
    (12, 1), // refl_sample (reflection ray reuse)
    (13, 1), // refl_weight
];

/// Binding of the auto exposure state buffer (`ExposureState` in `gbuffer.glsl`; not an
/// image, so not in [`BINDINGS`]).
pub const EXPOSURE_BINDING: u32 = 14;

/// `filter_img` indices of the two scratch images.
pub const PING: u32 = 2;
pub const PONG: u32 = 3;

/// Push constants of every denoiser pass (`DenoisePush` in `denoise_common.glsl`),
/// std430: sixteen 4-byte values (64 bytes), then the camera for specular virtual
/// motion (docs/learn/19): two matrices and the camera position, then the reflection
/// parameters (pixel angle, reused rays, frame): 224 bytes in all.
/// Above the 128 bytes Vulkan guarantees, but the trace pass already needs 220 and every
/// ray tracing GPU we target offers 256.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DenoisePush {
    pub render_size: [u32; 2],
    pub cur: u32,
    pub flags: u32,
    pub src: u32,
    pub dst: u32,
    pub step_size: u32,
    pub debug_view: u32,
    pub temporal_alpha: f32,
    pub moments_alpha: f32,
    pub exposure: f32,
    pub phi_luminance: f32,
    pub phi_normal: f32,
    pub phi_depth: f32,
    pub max_history: f32,
    pub enabled: u32,
    /// World -> clip of *last* frame's camera (unjittered), as in the trace pass.
    pub prev_view_proj: Mat4,
    /// Clip -> world of *this* frame's unjittered camera: turns a pixel into its view ray.
    pub inv_view_proj: Mat4,
    /// This frame's camera position (xyz; w unused, padding to 16 bytes).
    pub camera_position: [f32; 4],
    /// Reflections (docs/learn/19, "Noise while moving"): radians one render pixel spans,
    /// neighbor rays the resolve pass reuses (0 = off), the frame counter (rotates the
    /// reuse pattern; as a float, kept below 2^20 so it stays exact), unused.
    pub reflect_params: [f32; 4],
}

/// `flags` bit: ignore all history this frame.
pub const FLAG_RESET: u32 = 1;
/// `flags` bit (temporal pass): `src` holds the reconstructed A-SVGF gradient image.
pub const FLAG_GRADIENT: u32 = 2;
/// `flags` bit (temporal pass): the reflection resolve pass wrote the specular (with the
/// reused neighbor rays) and the smoothed hit distance into `filter_img[PONG]`.
pub const FLAG_RESOLVED: u32 = 4;
/// `flags` bit (temporal pass): the reflections contain lamp highlights
/// (`PostSettings::reflected_highlights`), which need the bigger 5x5 clamp box
/// (docs/learn/19, "Highlights inside reflections"). Bit 64 is left free: the DDGI
/// resampling branch uses it.
pub const FLAG_REFLECTED_HIGHLIGHTS: u32 = 128;
/// `flags` bit (composite): apply the GPU's adapted exposure (auto exposure,
/// docs/learn/30) instead of [`DenoisePush::exposure`].
pub const FLAG_AUTO_EXPOSURE: u32 = 8;
/// `flags` bit (composite): add every pixel's luminance to the exposure histogram.
pub const FLAG_METER: u32 = 16;
/// `flags` bit (composite): meter center-weighted (else every pixel the same).
pub const FLAG_METER_CENTER: u32 = 32;

impl DenoisePush {
    pub const SIZE: u32 = 64 + 64 + 64 + 16 + 16;

    /// Serialize in the shader's layout (no `unsafe` casting, see `trace_pass.rs`).
    pub fn to_bytes(self) -> Vec<u8> {
        let words: [u32; 16] = [
            self.render_size[0],
            self.render_size[1],
            self.cur,
            self.flags,
            self.src,
            self.dst,
            self.step_size,
            self.debug_view,
            self.temporal_alpha.to_bits(),
            self.moments_alpha.to_bits(),
            self.exposure.to_bits(),
            self.phi_luminance.to_bits(),
            self.phi_normal.to_bits(),
            self.phi_depth.to_bits(),
            self.max_history.to_bits(),
            self.enabled,
        ];
        // Matrices column-major, like GLSL's mat4 (and glam's to_cols_array).
        let floats = self
            .prev_view_proj
            .to_cols_array()
            .into_iter()
            .chain(self.inv_view_proj.to_cols_array())
            .chain(self.camera_position)
            .chain(self.reflect_params);
        words
            .iter()
            .flat_map(|w| w.to_ne_bytes())
            .chain(floats.flat_map(f32::to_ne_bytes))
            .collect()
    }
}

/// The denoiser's passes, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    Temporal = 0,
    Variance = 1,
    Atrous = 2,
    Composite = 3,
    /// A-SVGF: one à-trous pass over the temporal gradient image (one texel per stratum).
    Gradient = 4,
    /// Reflection resolve: neighbor ray reuse with the ratio estimator (before temporal).
    Reflect = 5,
}

/// Every image of the G-buffer and the denoiser, sized like the swapchain.
pub struct DenoiseImages {
    pub depth_normal: [Image; 2],
    pub object: [Image; 2],
    pub motion: Image,
    pub albedo: Image,
    pub diffuse: Image,
    pub specular: Image,
    pub base: Image,
    pub moments: [Image; 2],
    pub filter: [Image; 4],
    pub specular_history: [Image; 2],
    /// Raster path: which triangle each pixel sees (binding 11; also a color attachment).
    pub visibility: Image,
    /// Raster path: the depth buffer of the visibility pass (not in the set; only the
    /// rasterizer uses it).
    pub raster_depth: Image,
    /// Reflection ray reuse (docs/learn/19): each pixel's raw reflection sample and its
    /// weight + direction (bindings 12, 13).
    pub refl_sample: Image,
    pub refl_weight: Image,
}

impl DenoiseImages {
    /// Create them all, move them to GENERAL and clear them to zero (blocks briefly: call
    /// on resize, with the device idle).
    ///
    /// Memory: 168 bytes per pixel (155 MB at 1280x720, 348 MB at 1920x1080), 12 of them
    /// for the raster path (visibility + depth), 16 for reflection ray reuse.
    pub fn new(device: &Device, allocator: &GpuAllocator, extent: vk::Extent2D) -> Result<Self> {
        // STORAGE: read/written by compute shaders. TRANSFER_DST: cleared once below.
        let usage = vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST;
        let image =
            |name: &str, format| Image::new_2d(device, allocator, name, extent, format, usage);
        let pair = |name: &str, format| -> Result<[Image; 2]> {
            Ok([
                image(&format!("{name} 0"), format)?,
                image(&format!("{name} 1"), format)?,
            ])
        };
        let this = Self {
            depth_normal: pair("gbuffer depth+normal", DEPTH_NORMAL_FORMAT)?,
            object: pair("gbuffer object id", OBJECT_FORMAT)?,
            motion: image("gbuffer motion", MOTION_FORMAT)?,
            albedo: image("gbuffer albedo", ALBEDO_FORMAT)?,
            diffuse: image("lighting diffuse", LIGHTING_FORMAT)?,
            specular: image("lighting specular", LIGHTING_FORMAT)?,
            base: image("lighting base", LIGHTING_FORMAT)?,
            moments: pair("denoise moments", MOMENTS_FORMAT)?,
            filter: [
                image("denoise history 0", LIGHTING_FORMAT)?,
                image("denoise history 1", LIGHTING_FORMAT)?,
                image("denoise ping", LIGHTING_FORMAT)?,
                image("denoise pong", LIGHTING_FORMAT)?,
            ],
            specular_history: pair("denoise specular history", LIGHTING_FORMAT)?,
            // COLOR_ATTACHMENT too: the raster pass draws into it (in the GENERAL layout,
            // which attachments allow, so it never changes layout either).
            visibility: Image::new_2d(
                device,
                allocator,
                "raster visibility",
                extent,
                VISIBILITY_FORMAT,
                usage | vk::ImageUsageFlags::COLOR_ATTACHMENT,
            )?,
            raster_depth: Image::new_2d_aspect(
                device,
                allocator,
                "raster depth",
                extent,
                RASTER_DEPTH_FORMAT,
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
                vk::ImageAspectFlags::DEPTH,
            )?,
            refl_sample: image("reflection sample", LIGHTING_FORMAT)?,
            refl_weight: image("reflection weight", LIGHTING_FORMAT)?,
        };

        let images: Vec<vk::Image> = this.all().iter().map(|i| i.image).collect();
        one_time_submit(device, |cmd| {
            let d = &device.device;
            // UNDEFINED -> GENERAL (contents discarded: they are garbage anyway), then
            // clear to zero, then make the clear visible to compute shaders. Zero means
            // "sky, no history" everywhere, so even a frame that skipped the reset flag
            // would read nothing harmful.
            let to_general: Vec<_> = images
                .iter()
                .map(|&image| {
                    vk::ImageMemoryBarrier2::default()
                        .src_stage_mask(vk::PipelineStageFlags2::NONE)
                        .src_access_mask(vk::AccessFlags2::NONE)
                        .dst_stage_mask(vk::PipelineStageFlags2::CLEAR)
                        .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(image)
                        .subresource_range(color_subresource_range())
                })
                .collect();
            let to_compute = [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::CLEAR)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(
                    vk::AccessFlags2::SHADER_STORAGE_READ | vk::AccessFlags2::SHADER_STORAGE_WRITE,
                )];
            // All-zero bits: 0.0 for float formats and 0 for integer ones alike.
            let zero = vk::ClearColorValue { uint32: [0; 4] };
            // SAFETY: `cmd` is recording; the images are alive, in the layouts the
            // barriers say, and created with TRANSFER_DST usage.
            unsafe {
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_general),
                );
                for &image in &images {
                    d.cmd_clear_color_image(
                        cmd,
                        image,
                        vk::ImageLayout::GENERAL,
                        &zero,
                        &[color_subresource_range()],
                    );
                }
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().memory_barriers(&to_compute),
                );
            }
        })
        .context("failed to initialize the denoiser images")?;
        Ok(this)
    }

    fn all(&self) -> Vec<&Image> {
        let mut v: Vec<&Image> = Vec::with_capacity(18);
        v.extend(&self.depth_normal);
        v.extend(&self.object);
        v.extend([
            &self.motion,
            &self.albedo,
            &self.diffuse,
            &self.specular,
            &self.base,
        ]);
        v.extend(&self.moments);
        v.extend(&self.filter);
        v.extend(&self.specular_history);
        v.push(&self.visibility);
        v.push(&self.refl_sample);
        v.push(&self.refl_weight);
        v
    }

    /// The image views of binding `binding`, in array order (`output` for binding 10).
    fn views(&self, binding: u32, output: vk::ImageView) -> Vec<vk::ImageView> {
        let v = |images: &[Image]| images.iter().map(|i| i.view).collect();
        match binding {
            0 => v(&self.depth_normal),
            1 => v(&self.object),
            2 => vec![self.motion.view],
            3 => vec![self.albedo.view],
            4 => vec![self.diffuse.view],
            5 => vec![self.specular.view],
            6 => vec![self.base.view],
            7 => v(&self.moments),
            8 => v(&self.filter),
            9 => v(&self.specular_history),
            11 => vec![self.visibility.view],
            12 => vec![self.refl_sample.view],
            13 => vec![self.refl_weight.view],
            _ => vec![output],
        }
    }
}

/// Pipelines, layout and the descriptor set of the denoiser.
pub struct Denoiser {
    device: ash::Device,
    /// The set's layout; the ray tracing pass uses it as its set 2.
    pub set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    /// Indexed by [`Pass`].
    pipelines: [vk::Pipeline; 6],
    pool: vk::DescriptorPool,
    /// The one set (written by [`Denoiser::write_set`]).
    pub set: vk::DescriptorSet,
}

impl Denoiser {
    pub fn new(device: &Device) -> Result<Self> {
        anyhow::ensure!(
            device.limits.max_push_constants_size >= DenoisePush::SIZE,
            "GPU offers only {} bytes of push constants",
            device.limits.max_push_constants_size
        );
        let d = &device.device;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipelines: [vk::Pipeline::null(); 6],
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
        };
        let bindings: Vec<_> = BINDINGS
            .iter()
            .map(|&(binding, count)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(count)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            // The auto exposure state: a storage *buffer* (docs/learn/30), written once by
            // `write_exposure_buffer` (it never changes size, unlike the images).
            .chain([vk::DescriptorSetLayoutBinding::default()
                .binding(EXPOSURE_BINDING)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)])
            .collect();
        let total: u32 = BINDINGS.iter().map(|&(_, c)| c).sum();
        // SAFETY: valid device and create infos. Every handle is stored in `this` right
        // away, so `Drop` cleans up if a later step fails (null handles are ignored).
        unsafe {
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(DenoisePush::SIZE)];
            let layouts = [this.set_layout];
            this.pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            let sizes = [
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(total),
                vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1),
            ];
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            this.set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(this.pool)
                    .set_layouts(&layouts),
            )?[0];
        }

        let shaders = [
            (shader::DENOISE_TEMPORAL_COMP, "denoise_temporal.comp"),
            (shader::DENOISE_VARIANCE_COMP, "denoise_variance.comp"),
            (shader::DENOISE_ATROUS_COMP, "denoise_atrous.comp"),
            (shader::DENOISE_COMPOSITE_COMP, "denoise_composite.comp"),
            (shader::DENOISE_GRADIENT_COMP, "denoise_gradient.comp"),
            (shader::DENOISE_REFLECT_COMP, "denoise_reflect.comp"),
        ];
        for (i, (spirv, name)) in shaders.into_iter().enumerate() {
            let module = shader::create_module(d, spirv, name)?;
            let info = [vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(module)
                        .name(c"main"),
                )
                .layout(this.pipeline_layout)];
            // SAFETY: the module and layout are valid and match the shader's interface.
            let created =
                unsafe { d.create_compute_pipelines(vk::PipelineCache::null(), &info, None) };
            // SAFETY: the module is only needed while creating the pipeline.
            unsafe { d.destroy_shader_module(module, None) };
            this.pipelines[i] = created
                .map_err(|(_, e)| e)
                .with_context(|| format!("failed to create the {name} pipeline"))?[0];
        }
        Ok(this)
    }

    /// Point the set at `images` and the renderer's `output` image. Only while no
    /// submitted frame uses the set (the device is idle: after creating the images).
    pub fn write_set(&self, images: &DenoiseImages, output: vk::ImageView) {
        let infos: Vec<Vec<vk::DescriptorImageInfo>> = BINDINGS
            .iter()
            .map(|&(binding, _)| {
                images
                    .views(binding, output)
                    .into_iter()
                    .map(|view| {
                        vk::DescriptorImageInfo::default()
                            .image_view(view)
                            .image_layout(vk::ImageLayout::GENERAL)
                    })
                    .collect()
            })
            .collect();
        let writes: Vec<_> = BINDINGS
            .iter()
            .zip(&infos)
            .map(|(&(binding, _), info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(info)
            })
            .collect();
        // SAFETY: the set is not in use by the GPU (see doc comment); the views are valid
        // and live until the next `write_set` (the renderer replaces images only while
        // the device is idle, then rewrites the set).
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    /// Point binding 14 at the auto exposure state buffer (`exposure/pass.rs`). Once,
    /// right after creation, before any frame uses the set.
    pub fn write_exposure_buffer(&self, buffer: vk::Buffer) {
        let info = [vk::DescriptorBufferInfo::default()
            .buffer(buffer)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(EXPOSURE_BINDING)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info)];
        // SAFETY: the set is not in use by the GPU yet (called during renderer creation)
        // and the buffer is valid. The Renderer keeps the buffer alive as long as frames
        // may use the set, and drops both only once the device is idle.
        unsafe { self.device.update_descriptor_sets(&write, &[]) };
    }

    /// Record one pass over `extent` pixels.
    pub fn dispatch(
        &self,
        cmd: vk::CommandBuffer,
        pass: Pass,
        push: &DenoisePush,
        extent: vk::Extent2D,
    ) {
        let bytes = push.to_bytes();
        // SAFETY: `cmd` is recording; pipeline, layout and set are valid and compatible;
        // the push constant bytes match the declared range.
        unsafe {
            self.device.cmd_bind_pipeline(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipelines[pass as usize],
            );
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.set],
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

impl Drop for Denoiser {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. The pool
        // frees the set. Null handles (failed construction) are ignored.
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            for p in self.pipelines {
                self.device.destroy_pipeline(p, None);
            }
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// "Everything compute shaders wrote so far is finished and visible to the compute
/// shaders that follow": the barrier between two passes (read-after-write: the next pass
/// reads what this one wrote, as a storage image or through a sampler; write-after-read:
/// it may overwrite what this one read).
///
/// A *global* memory barrier (no image named): it covers every image at once, which is
/// what we want between whole passes, and costs the same as per-image barriers.
pub fn record_compute_barrier(device: &ash::Device, cmd: vk::CommandBuffer) {
    let barrier = [vk::MemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
        .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
        .dst_access_mask(
            vk::AccessFlags2::SHADER_SAMPLED_READ
                | vk::AccessFlags2::SHADER_STORAGE_READ
                | vk::AccessFlags2::SHADER_STORAGE_WRITE,
        )];
    // SAFETY: `cmd` is recording.
    unsafe {
        device.cmd_pipeline_barrier2(
            cmd,
            &vk::DependencyInfo::default().memory_barriers(&barrier),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_match_glsl_layout() {
        let push = DenoisePush {
            render_size: [1280, 720],
            cur: 1,
            flags: FLAG_RESET,
            src: 2,
            dst: 3,
            step_size: 8,
            debug_view: 5,
            temporal_alpha: 0.1,
            moments_alpha: 0.2,
            exposure: 0.6,
            phi_luminance: 4.0,
            phi_normal: 64.0,
            phi_depth: 1.0,
            max_history: 32.0,
            enabled: 1,
            prev_view_proj: Mat4::from_cols_array(&std::array::from_fn(|i| i as f32)),
            inv_view_proj: Mat4::from_cols_array(&std::array::from_fn(|i| 100.0 + i as f32)),
            camera_position: [7.0, 8.0, 9.0, 0.0],
            reflect_params: [0.001, 8.0, 42.0, 0.0],
        };
        let bytes = push.to_bytes();
        assert_eq!(bytes.len(), DenoisePush::SIZE as usize);
        let u = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        let f = |o: usize| f32::from_bits(u(o));
        assert_eq!((u(0), u(4)), (1280, 720));
        assert_eq!((u(8), u(12), u(16), u(20)), (1, 1, 2, 3));
        assert_eq!((u(24), u(28)), (8, 5));
        assert_eq!((f(32), f(36), f(40)), (0.1, 0.2, 0.6));
        assert_eq!((f(44), f(48), f(52), f(56)), (4.0, 64.0, 1.0, 32.0));
        assert_eq!(u(60), 1);
        // mat4 at 64 and 128 (column-major), vec4 at 192.
        assert_eq!((f(64), f(68), f(124)), (0.0, 1.0, 15.0));
        assert_eq!((f(128), f(188)), (100.0, 115.0));
        assert_eq!((f(192), f(196), f(200)), (7.0, 8.0, 9.0));
        // vec4 reflect_params at 208.
        assert_eq!((f(208), f(212), f(216)), (0.001, 8.0, 42.0));
    }

    #[test]
    fn reflected_highlights_flag_matches_glsl() {
        let glsl = include_str!("../../../../shaders/denoise_common.glsl");
        assert!(glsl.contains(&format!(
            "const uint FLAG_REFLECTED_HIGHLIGHTS = {FLAG_REFLECTED_HIGHLIGHTS}u;"
        )));
        let others = FLAG_RESET
            | FLAG_GRADIENT
            | FLAG_RESOLVED
            | FLAG_AUTO_EXPOSURE
            | FLAG_METER
            | FLAG_METER_CENTER;
        assert_eq!(others & FLAG_REFLECTED_HIGHLIGHTS, 0);
    }

    #[test]
    fn composite_exposure_flags_match_glsl() {
        let glsl = include_str!("../../../../shaders/denoise_composite.comp");
        for (name, value) in [
            ("FLAG_AUTO_EXPOSURE", FLAG_AUTO_EXPOSURE),
            ("FLAG_METER", FLAG_METER),
            ("FLAG_METER_CENTER", FLAG_METER_CENTER),
        ] {
            assert!(
                glsl.contains(&format!("const uint {name} = {value}u;")),
                "{name}"
            );
        }
        // Distinct from the other passes' bits.
        let all = [
            FLAG_RESET,
            FLAG_GRADIENT,
            FLAG_RESOLVED,
            FLAG_AUTO_EXPOSURE,
            FLAG_METER,
            FLAG_METER_CENTER,
        ];
        assert_eq!(all.iter().fold(0, |a, b| a | b).count_ones(), 6);
    }

    #[test]
    fn bindings_match_gbuffer_glsl() {
        // 21 images in 14 bindings; binding numbers are 0..=13 in order.
        assert_eq!(BINDINGS.iter().map(|&(_, c)| c).sum::<u32>(), 21);
        for (i, &(b, _)) in BINDINGS.iter().enumerate() {
            assert_eq!(b as usize, i);
        }
        let glsl = include_str!("../../../../shaders/gbuffer.glsl");
        for &(binding, count) in &BINDINGS {
            let line = glsl
                .lines()
                .find(|l| l.contains(&format!("binding = {binding},")))
                .unwrap_or_else(|| panic!("binding {binding} missing in gbuffer.glsl"));
            let array = count > 1;
            assert_eq!(
                line.contains(&format!("[{count}];")),
                array,
                "binding {binding}: {line}"
            );
        }
    }
}
