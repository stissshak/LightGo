//! The Vulkan side of anti-aliasing, upscaling and sharpening: the images, SMAA's lookup
//! textures, one descriptor set, seven compute pipelines, and the order they run in.
//!
//! **Images.** Five RGBA16F color images, all as big as the swapchain, used by index
//! (`post_tex[i]` / `post_img[i]` in `post_common.glsl`): [`SCENE`] (the composite's
//! output at render resolution, what the denoiser's binding 10 points at), two scratch
//! images [`A`] and [`B`], and the TAA history pair [`HISTORY`]. Plus SMAA's edges and
//! blending weights (RGBA8). Each frame uses only the top-left `render_size` or
//! `output_size` pixels, so neither a render scale change nor an editor panel drag
//! reallocates anything (the price: at scale 0.5 the render-resolution images are 4x
//! larger than needed, ~50 bytes per swapchain pixel in total).
//!
//! **Two views of one image.** A compute shader can *write* an image only as a storage
//! image (`imageStore`), but filtered reads (bilinear, which FXAA, SMAA and the bicubic
//! resampler are built on) need a *sampled* image and a sampler. So every image is bound
//! twice, once each way, and lives in the `GENERAL` layout, which allows both (like the
//! denoiser's images, they are moved there once and never leave). The renderer blits the
//! final one to the swapchain straight from `GENERAL`.
//!
//! **Pipeline layout.** Set 0 = this set, set 1 = the denoiser's G-buffer set (TAA reads
//! depth and motion vectors from it). Push constants: [`PostPush`].

use anyhow::{Context, Result};
use ash::vk;
use lg_math::Vec2;

use super::math::{MAX_RENDER_SCALE, jitter_offset};
use super::{AntiAliasing, PostSettings, UpscaleImage, UpscaleInputs, Upscaler};
use crate::denoise::pass::record_compute_barrier;
use crate::gpu_timer::GpuTimer;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation, one_time_submit};
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// Workgroup size; must match `local_size_x/y` in the shaders.
const GROUP_SIZE: u32 = 8;

/// Color images (HDR-capable linear RGBA, like the composite output).
pub const COLOR_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
/// SMAA's edges and weights: values in 0..1 that need bilinear filtering; 8 bits are what
/// the reference uses (its searches are tuned for 8-bit filtering precision).
pub const SMAA_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// Indices of the color images (`post_tex` / `post_img` arrays).
pub const SCENE: u32 = 0;
pub const A: u32 = 1;
pub const B: u32 = 2;
pub const HISTORY: [u32; 2] = [3, 4];
const COLOR_IMAGES: usize = 5;

/// SMAA area texture: 160 x 560, two 8-bit channels (see `data/smaa/README.md`).
const SMAA_AREA: &[u8] = include_bytes!("../../data/smaa/area_tex.bin");
const SMAA_AREA_SIZE: (u32, u32) = (160, 560);
/// SMAA search texture: 64 x 16, one 8-bit channel.
const SMAA_SEARCH: &[u8] = include_bytes!("../../data/smaa/search_tex.bin");
const SMAA_SEARCH_SIZE: (u32, u32) = (64, 16);

/// (binding, type, count) of the set, see `post_common.glsl`.
const BINDINGS: [(u32, vk::DescriptorType, u32); 9] = [
    (0, vk::DescriptorType::SAMPLER, 1),       // s_linear
    (1, vk::DescriptorType::SAMPLED_IMAGE, 5), // post_tex[5]
    (2, vk::DescriptorType::STORAGE_IMAGE, 5), // post_img[5]
    (3, vk::DescriptorType::SAMPLED_IMAGE, 1), // smaa_edges_tex
    (4, vk::DescriptorType::STORAGE_IMAGE, 1), // smaa_edges_img
    (5, vk::DescriptorType::SAMPLED_IMAGE, 1), // smaa_weights_tex
    (6, vk::DescriptorType::STORAGE_IMAGE, 1), // smaa_weights_img
    (7, vk::DescriptorType::SAMPLED_IMAGE, 1), // smaa_area_tex
    (8, vk::DescriptorType::SAMPLED_IMAGE, 1), // smaa_search_tex
];

/// The post passes (index into the pipeline array).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostPass {
    Taa = 0,
    Fxaa = 1,
    SmaaEdges = 2,
    SmaaWeights = 3,
    SmaaBlend = 4,
    Upscale = 5,
    Cas = 6,
}

/// Push constants of every post pass (`PostPush` in `post_common.glsl`), std430: thirteen
/// 4-byte values, 52 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PostPush {
    pub render_size: [u32; 2],
    pub output_size: [u32; 2],
    pub jitter: [f32; 2],
    pub jitter_delta: [f32; 2],
    pub src: u32,
    pub dst: u32,
    pub gbuffer_parity: u32,
    pub flags: u32,
    pub sharpness: f32,
}

/// `flags` bit: ignore the TAA history this frame.
pub const FLAG_RESET: u32 = 1;

impl PostPush {
    pub const SIZE: u32 = 52;

    /// Serialize in the shader's layout (no `unsafe` casting, see `trace_pass.rs`).
    pub fn to_bytes(self) -> Vec<u8> {
        let words: [u32; 13] = [
            self.render_size[0],
            self.render_size[1],
            self.output_size[0],
            self.output_size[1],
            self.jitter[0].to_bits(),
            self.jitter[1].to_bits(),
            self.jitter_delta[0].to_bits(),
            self.jitter_delta[1].to_bits(),
            self.src,
            self.dst,
            self.gbuffer_parity,
            self.flags,
            self.sharpness.to_bits(),
        ];
        words.iter().flat_map(|w| w.to_ne_bytes()).collect()
    }
}

/// The post-processing images, sized like the swapchain.
pub struct PostImages {
    /// Indexed by [`SCENE`], [`A`], [`B`], [`HISTORY`].
    pub color: [Image; COLOR_IMAGES],
    pub smaa_edges: Image,
    pub smaa_weights: Image,
}

impl PostImages {
    /// Create them, move them to GENERAL and clear them (blocks briefly: call on resize,
    /// with the device idle).
    pub fn new(device: &Device, allocator: &GpuAllocator, extent: vk::Extent2D) -> Result<Self> {
        // STORAGE: written by compute shaders. SAMPLED: read through the sampler.
        // TRANSFER_DST: cleared once below. TRANSFER_SRC (color): blitted to the
        // swapchain, or copied for a screenshot.
        let usage = vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_DST;
        let color = |name: &str| {
            Image::new_2d(
                device,
                allocator,
                name,
                extent,
                COLOR_FORMAT,
                usage | vk::ImageUsageFlags::TRANSFER_SRC,
            )
        };
        let this = Self {
            color: [
                color("post scene (composite output)")?,
                color("post A")?,
                color("post B")?,
                color("TAA history 0")?,
                color("TAA history 1")?,
            ],
            smaa_edges: Image::new_2d(device, allocator, "SMAA edges", extent, SMAA_FORMAT, usage)?,
            smaa_weights: Image::new_2d(
                device,
                allocator,
                "SMAA weights",
                extent,
                SMAA_FORMAT,
                usage,
            )?,
        };
        let images: Vec<vk::Image> = this
            .color
            .iter()
            .chain([&this.smaa_edges, &this.smaa_weights])
            .map(|i| i.image)
            .collect();
        one_time_submit(device, |cmd| {
            let d = &device.device;
            // UNDEFINED -> GENERAL, clear (no NaN or garbage can ever be read, even by a
            // filter tap that strays outside this frame's rectangle), then make the clear
            // visible to every later compute read and to transfers.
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
            let after_clear = [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::CLEAR)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(
                    vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::ALL_TRANSFER,
                )
                .dst_access_mask(
                    vk::AccessFlags2::SHADER_SAMPLED_READ
                        | vk::AccessFlags2::SHADER_STORAGE_READ
                        | vk::AccessFlags2::SHADER_STORAGE_WRITE
                        | vk::AccessFlags2::TRANSFER_READ,
                )];
            let black = vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            };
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
                        &black,
                        &[color_subresource_range()],
                    );
                }
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().memory_barriers(&after_clear),
                );
            }
        })
        .context("failed to initialize the post-processing images")?;
        Ok(this)
    }

    /// The composite's output (render resolution), what the denoiser's binding 10 is.
    #[must_use]
    pub fn scene(&self) -> &Image {
        &self.color[SCENE as usize]
    }

    /// Color image `index`.
    #[must_use]
    pub fn image(&self, index: u32) -> &Image {
        &self.color[index as usize]
    }
}

/// Pipelines, set, sampler and SMAA lookup textures of the post passes.
pub struct PostProcessor {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    /// Indexed by [`PostPass`].
    pipelines: [vk::Pipeline; 7],
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    smaa_area: Image,
    smaa_search: Image,
}

impl PostProcessor {
    /// `gbuffer_layout`: the denoiser's set layout, bound as set 1 (TAA reads depth and
    /// motion from it).
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        gbuffer_layout: vk::DescriptorSetLayout,
    ) -> Result<Self> {
        anyhow::ensure!(
            device.limits.max_push_constants_size >= PostPush::SIZE,
            "GPU offers only {} bytes of push constants",
            device.limits.max_push_constants_size
        );
        let d = &device.device;
        let smaa_area = upload_lookup_texture(
            device,
            allocator,
            "SMAA area texture",
            SMAA_AREA,
            SMAA_AREA_SIZE,
            vk::Format::R8G8_UNORM,
        )?;
        let smaa_search = upload_lookup_texture(
            device,
            allocator,
            "SMAA search texture",
            SMAA_SEARCH,
            SMAA_SEARCH_SIZE,
            vk::Format::R8_UNORM,
        )?;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipelines: [vk::Pipeline::null(); 7],
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            sampler: vk::Sampler::null(),
            smaa_area,
            smaa_search,
        };
        let bindings: Vec<_> = BINDINGS
            .iter()
            .map(|&(binding, ty, count)| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(ty)
                    .descriptor_count(count)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let pool_sizes: Vec<_> = [
            vk::DescriptorType::SAMPLER,
            vk::DescriptorType::SAMPLED_IMAGE,
            vk::DescriptorType::STORAGE_IMAGE,
        ]
        .into_iter()
        .map(|ty| {
            vk::DescriptorPoolSize::default().ty(ty).descriptor_count(
                BINDINGS
                    .iter()
                    .filter(|&&(_, t, _)| t == ty)
                    .map(|&(_, _, c)| c)
                    .sum(),
            )
        })
        .collect();
        // SAFETY: valid device and create infos. Every handle is stored in `this` right
        // away, so `Drop` cleans up if a later step fails (null handles are ignored).
        unsafe {
            // Bilinear, clamp-to-edge: filter taps at the image border repeat the edge
            // texel instead of wrapping around to the other side.
            this.sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .max_lod(0.0),
                None,
            )?;
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(PostPush::SIZE)];
            let layouts = [this.set_layout, gbuffer_layout];
            this.pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push),
                None,
            )?;
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            this.set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(this.pool)
                    .set_layouts(&[this.set_layout]),
            )?[0];
        }

        let shaders = [
            (shader::POST_TAA_COMP, "post_taa.comp"),
            (shader::POST_FXAA_COMP, "post_fxaa.comp"),
            (shader::POST_SMAA_EDGES_COMP, "post_smaa_edges.comp"),
            (shader::POST_SMAA_WEIGHTS_COMP, "post_smaa_weights.comp"),
            (shader::POST_SMAA_BLEND_COMP, "post_smaa_blend.comp"),
            (shader::POST_UPSCALE_COMP, "post_upscale.comp"),
            (shader::POST_CAS_COMP, "post_cas.comp"),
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
        // The lookup textures never change: point the set at them now.
        this.write_lookup_textures();
        Ok(this)
    }

    fn write_lookup_textures(&self) {
        let sampler = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
        let sampled = |view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)]
        };
        let area = sampled(self.smaa_area.view);
        let search = sampled(self.smaa_search.view);
        let writes = [
            self.write(0, vk::DescriptorType::SAMPLER, &sampler),
            self.write(7, vk::DescriptorType::SAMPLED_IMAGE, &area),
            self.write(8, vk::DescriptorType::SAMPLED_IMAGE, &search),
        ];
        // SAFETY: called once, before the set is ever bound; the sampler and views live
        // as long as `self`.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    fn write<'a>(
        &self,
        binding: u32,
        ty: vk::DescriptorType,
        info: &'a [vk::DescriptorImageInfo],
    ) -> vk::WriteDescriptorSet<'a> {
        vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(binding)
            .descriptor_type(ty)
            .image_info(info)
    }

    /// Point the set at `images`. Only while no submitted frame uses the set (the device
    /// is idle: after creating the images).
    pub fn write_set(&self, images: &PostImages) {
        let general = |view| {
            vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)
        };
        let color: Vec<_> = images.color.iter().map(|i| general(i.view)).collect();
        let edges = [general(images.smaa_edges.view)];
        let weights = [general(images.smaa_weights.view)];
        let writes = [
            self.write(1, vk::DescriptorType::SAMPLED_IMAGE, &color),
            self.write(2, vk::DescriptorType::STORAGE_IMAGE, &color),
            self.write(3, vk::DescriptorType::SAMPLED_IMAGE, &edges),
            self.write(4, vk::DescriptorType::STORAGE_IMAGE, &edges),
            self.write(5, vk::DescriptorType::SAMPLED_IMAGE, &weights),
            self.write(6, vk::DescriptorType::STORAGE_IMAGE, &weights),
        ];
        // SAFETY: the set is not in use by the GPU (see doc comment); the views are valid
        // and live until the next `write_set` (images are replaced only while the device
        // is idle, then the set is rewritten).
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
    }

    /// Record one pass over `extent` pixels, followed by a compute -> compute barrier.
    fn dispatch(
        &self,
        cmd: vk::CommandBuffer,
        pass: PostPass,
        push: &PostPush,
        extent: (u32, u32),
        gbuffer_set: vk::DescriptorSet,
    ) {
        let bytes = push.to_bytes();
        // SAFETY: `cmd` is recording; pipeline, layout and sets are valid and compatible;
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
                &[self.set, gbuffer_set],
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
                extent.0.div_ceil(GROUP_SIZE),
                extent.1.div_ceil(GROUP_SIZE),
                1,
            );
        }
        record_compute_barrier(&self.device, cmd);
    }
}

impl Drop for PostProcessor {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. The pool
        // frees the set. Null handles (failed construction) are ignored. The lookup
        // textures drop themselves after this.
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            for p in self.pipelines {
                self.device.destroy_pipeline(p, None);
            }
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
        }
    }
}

/// Upload a small constant texture (SMAA's lookup tables) and leave it in
/// `SHADER_READ_ONLY_OPTIMAL` for good.
fn upload_lookup_texture(
    device: &Device,
    allocator: &GpuAllocator,
    name: &str,
    bytes: &[u8],
    (width, height): (u32, u32),
    format: vk::Format,
) -> Result<Image> {
    let mut staging = Buffer::new(
        device,
        allocator,
        &format!("{name} (staging)"),
        bytes.len() as u64,
        vk::BufferUsageFlags::TRANSFER_SRC,
        MemoryLocation::CpuToGpu,
    )?;
    staging.write(0, bytes)?;
    let image = Image::new_2d(
        device,
        allocator,
        name,
        vk::Extent2D { width, height },
        format,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
    )?;
    one_time_submit(device, |cmd| {
        let barrier = |old, new, src_stage, src_access, dst_stage, dst_access| {
            [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(src_stage)
                .src_access_mask(src_access)
                .dst_stage_mask(dst_stage)
                .dst_access_mask(dst_access)
                .old_layout(old)
                .new_layout(new)
                .image(image.image)
                .subresource_range(color_subresource_range())]
        };
        let to_dst = barrier(
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags2::NONE,
            vk::AccessFlags2::NONE,
            vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::TRANSFER_WRITE,
        );
        let to_read = barrier(
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::TRANSFER_WRITE,
            vk::PipelineStageFlags2::COMPUTE_SHADER,
            vk::AccessFlags2::SHADER_SAMPLED_READ,
        );
        // Rows tightly packed (row length 0 = width).
        let region = [vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })];
        // SAFETY: `cmd` is recording; the staging buffer holds width x height texels of
        // `format`; the image is in the layouts the barriers say.
        unsafe {
            let d = &device.device;
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_dst),
            );
            d.cmd_copy_buffer_to_image(
                cmd,
                staging.buffer,
                image.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_read),
            );
        }
    })
    .with_context(|| format!("failed to upload the {name}"))?;
    // `one_time_submit` waited: the staging buffer may go.
    drop(staging);
    Ok(image)
}

/// Jitter state carried from frame to frame (TAA only).
#[derive(Debug, Default, Clone, Copy)]
pub struct Jitter {
    /// Frames jittered so far (picks the Halton element).
    frame: u32,
    /// Last rendered frame's jitter (render pixels).
    prev: Vec2,
}

impl Jitter {
    /// This frame's jitter in render pixels (zero when the mode is not temporal).
    #[must_use]
    pub fn current(&self, temporal: bool, phases: u32) -> Vec2 {
        if temporal {
            jitter_offset(self.frame, phases)
        } else {
            Vec2::ZERO
        }
    }

    /// `jitter` minus last frame's: what the motion vectors contain on top of the
    /// scene's motion. Zero after a history reset, matching the denoiser's rule that the
    /// "previous camera" of a reset frame is this frame's own (jittered) camera.
    #[must_use]
    pub fn delta(&self, jitter: Vec2, reset: bool) -> Vec2 {
        if reset {
            Vec2::ZERO
        } else {
            jitter - self.prev
        }
    }

    /// The frame was submitted with `jitter`.
    pub fn commit(&mut self, jitter: Vec2) {
        self.prev = jitter;
        self.frame = self.frame.wrapping_add(1);
    }
}

/// Everything one frame's post chain needs.
pub struct PostFrame<'a> {
    pub settings: PostSettings,
    pub render_size: vk::Extent2D,
    pub output_size: vk::Extent2D,
    pub jitter: Vec2,
    pub jitter_delta: Vec2,
    pub exposure: f32,
    pub reset: bool,
    /// Parity of the denoiser's double-buffered G-buffer images (this frame's copy).
    pub gbuffer_parity: u32,
    /// Which TAA history image this frame writes (the other holds last frame's).
    pub history_parity: u32,
    pub gbuffer_set: vk::DescriptorSet,
    /// Depth and motion images of the G-buffer (for [`UpscaleInputs`]).
    pub depth: UpscaleImage,
    pub motion: UpscaleImage,
    pub images: &'a PostImages,
}

/// Record the post chain after the composite (whose output is [`SCENE`]); returns the
/// index of the color image holding the final frame (`output_size` pixels, or
/// `render_size` = `output_size` when nothing ran). Every pass is followed by a compute
/// barrier.
///
/// ```text
/// Off  : SCENE                                   [-> upscale]  [-> CAS]
/// FXAA : SCENE -> fxaa -> A                      [-> upscale]  [-> CAS]
/// SMAA : SCENE -> edges -> weights -> blend -> A [-> upscale]  [-> CAS]
/// TAA  : SCENE (+ history[1-p]) -> taa -> history[p]           [-> CAS]
/// ```
/// (upscale only when the render size differs; each step writes A or B, whichever the
/// previous one did not.)
pub fn record_post(
    post: &PostProcessor,
    cmd: vk::CommandBuffer,
    mut timer: Option<(&mut GpuTimer, usize)>,
    frame: &PostFrame<'_>,
) -> u32 {
    let mut mark = |label| {
        if let Some((t, slot)) = &mut timer {
            t.mark(cmd, *slot, label);
        }
    };
    let r = (frame.render_size.width, frame.render_size.height);
    let o = (frame.output_size.width, frame.output_size.height);
    let base = PostPush {
        render_size: [r.0, r.1],
        output_size: [o.0, o.1],
        jitter: frame.jitter.to_array(),
        jitter_delta: frame.jitter_delta.to_array(),
        gbuffer_parity: frame.gbuffer_parity,
        flags: if frame.reset { FLAG_RESET } else { 0 },
        sharpness: frame.settings.sharpen,
        ..PostPush::default()
    };
    let run = |pass, src, dst, extent: (u32, u32)| {
        post.dispatch(
            cmd,
            pass,
            &PostPush { src, dst, ..base },
            extent,
            frame.gbuffer_set,
        );
    };
    let spare = |cur: u32| if cur == A { B } else { A };
    // One more column and row than the render size: SMAA's "no edge" border.
    let bordered = (r.0 + 1, r.1 + 1);

    let mut cur = SCENE;
    match frame.settings.aa {
        AntiAliasing::Off => {}
        AntiAliasing::Fxaa => {
            run(PostPass::Fxaa, SCENE, A, r);
            mark("fxaa");
            cur = A;
        }
        AntiAliasing::Smaa => {
            run(PostPass::SmaaEdges, SCENE, A, bordered);
            mark("smaa_edges");
            run(PostPass::SmaaWeights, SCENE, A, bordered);
            mark("smaa_weights");
            run(PostPass::SmaaBlend, SCENE, A, r);
            mark("smaa_blend");
            cur = A;
        }
        AntiAliasing::Taa => {
            let output = frame.images.image(A);
            let inputs = UpscaleInputs {
                color: upscale_image(frame.images.scene(), frame.render_size),
                depth: frame.depth,
                motion: frame.motion,
                jitter: frame.jitter,
                jitter_delta: frame.jitter_delta,
                exposure: frame.exposure,
                reset: frame.reset,
                output: upscale_image(output, frame.output_size),
            };
            let mut taa = TemporalAa {
                post,
                base,
                history_parity: frame.history_parity,
                gbuffer_set: frame.gbuffer_set,
                images: frame.images,
            };
            let result = taa.record(cmd, &inputs);
            mark(taa.name());
            cur = frame
                .images
                .color
                .iter()
                .position(|i| i.image == result.image)
                .map_or(SCENE, |i| i as u32);
        }
    }
    let upscaled = !frame.settings.aa.is_temporal() && r != o;
    if upscaled {
        let dst = spare(cur);
        run(PostPass::Upscale, cur, dst, o);
        mark("upscale");
        cur = dst;
    }
    if frame.settings.sharpen > 0.0 {
        let dst = spare(cur);
        run(PostPass::Cas, cur, dst, o);
        mark("cas");
        cur = dst;
    }
    cur
}

fn upscale_image(image: &Image, size: vk::Extent2D) -> UpscaleImage {
    UpscaleImage {
        image: image.image,
        view: image.view,
        format: COLOR_FORMAT,
        size,
    }
}

/// The built-in temporal upscaler (TAA at render scale 1, TAAU below):
/// `shaders/post_taa.comp`, history in [`HISTORY`]. Reads its inputs through the post
/// and G-buffer descriptor sets, which point at the same images as [`UpscaleInputs`].
struct TemporalAa<'a> {
    post: &'a PostProcessor,
    base: PostPush,
    history_parity: u32,
    gbuffer_set: vk::DescriptorSet,
    images: &'a PostImages,
}

impl Upscaler for TemporalAa<'_> {
    fn name(&self) -> &'static str {
        "taa"
    }

    fn record(&mut self, cmd: vk::CommandBuffer, inputs: &UpscaleInputs) -> UpscaleImage {
        let cur = self.history_parity as usize & 1;
        let push = PostPush {
            src: HISTORY[1 - cur],
            dst: HISTORY[cur],
            flags: if inputs.reset { FLAG_RESET } else { 0 },
            ..self.base
        };
        let out = (inputs.output.size.width, inputs.output.size.height);
        self.post
            .dispatch(cmd, PostPass::Taa, &push, out, self.gbuffer_set);
        // The history doubles as the output: sharpening reads it, never writes it (a
        // sharpened history would sharpen itself again every frame).
        upscale_image(self.images.image(HISTORY[cur]), inputs.output.size)
    }
}

/// The render size for this frame: the output size scaled by `settings.render_scale`.
#[must_use]
pub fn render_size(output: vk::Extent2D, settings: &PostSettings) -> vk::Extent2D {
    let scale = if settings.render_scale >= MAX_RENDER_SCALE {
        1.0
    } else {
        settings.render_scale
    };
    let (width, height) = super::math::render_extent((output.width, output.height), scale);
    vk::Extent2D { width, height }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_match_glsl_layout() {
        let push = PostPush {
            render_size: [960, 540],
            output_size: [1920, 1080],
            jitter: [0.25, -0.125],
            jitter_delta: [0.5, 0.375],
            src: 3,
            dst: 4,
            gbuffer_parity: 1,
            flags: FLAG_RESET,
            sharpness: 0.6,
        };
        let bytes = push.to_bytes();
        assert_eq!(bytes.len(), PostPush::SIZE as usize);
        let u = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        let f = |o: usize| f32::from_bits(u(o));
        assert_eq!((u(0), u(4), u(8), u(12)), (960, 540, 1920, 1080));
        assert_eq!((f(16), f(20), f(24), f(28)), (0.25, -0.125, 0.5, 0.375));
        assert_eq!((u(32), u(36), u(40), u(44)), (3, 4, 1, FLAG_RESET));
        assert_eq!(f(48), 0.6);
        // The GLSL block lists the same fields in the same order.
        let glsl = include_str!("../../../../shaders/post_common.glsl");
        let block = &glsl[glsl.find("uniform PostPush").unwrap()..];
        let block = &block[..block.find("} pc;").unwrap()];
        let fields: Vec<&str> = block
            .lines()
            .skip(1)
            .filter_map(|l| l.split(';').next()?.split_whitespace().nth(1))
            .collect();
        assert_eq!(
            fields,
            [
                "render_size",
                "output_size",
                "jitter",
                "jitter_delta",
                "src",
                "dst",
                "gbuffer_parity",
                "flags",
                "sharpness"
            ]
        );
    }

    #[test]
    fn bindings_match_post_common_glsl() {
        let glsl = include_str!("../../../../shaders/post_common.glsl");
        for (i, &(binding, ty, count)) in BINDINGS.iter().enumerate() {
            assert_eq!(binding as usize, i);
            let line = glsl
                .lines()
                .find(|l| {
                    l.contains(&format!("binding = {binding},"))
                        || l.contains(&format!("binding = {binding})"))
                })
                .unwrap_or_else(|| panic!("binding {binding} missing in post_common.glsl"));
            let kind = match ty {
                vk::DescriptorType::SAMPLER => "uniform sampler ",
                vk::DescriptorType::SAMPLED_IMAGE => "uniform texture2D ",
                _ => "uniform image2D ",
            };
            assert!(line.contains(kind), "binding {binding}: {line}");
            assert_eq!(line.contains(&format!("[{count}];")), count > 1, "{line}");
        }
        assert_eq!(
            BINDINGS.iter().find(|b| b.0 == 1).map(|b| b.2 as usize),
            Some(COLOR_IMAGES)
        );
    }

    #[test]
    fn smaa_lookup_textures_are_the_reference_data() {
        assert_eq!(
            SMAA_AREA.len(),
            (SMAA_AREA_SIZE.0 * SMAA_AREA_SIZE.1 * 2) as usize
        );
        assert_eq!(
            SMAA_SEARCH.len(),
            (SMAA_SEARCH_SIZE.0 * SMAA_SEARCH_SIZE.1) as usize
        );
        // FNV-1a over the bytes: catches a truncated or altered file (the README lists
        // the SHA-256 of the originals).
        let fnv = |bytes: &[u8]| {
            bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
        };
        assert_eq!(fnv(SMAA_AREA), AREA_FNV);
        assert_eq!(fnv(SMAA_SEARCH), SEARCH_FNV);
    }

    const AREA_FNV: u64 = 0x247a_58bb_ba65_292d;
    const SEARCH_FNV: u64 = 0x21c1_fcf0_aa63_1065;

    #[test]
    fn jitter_is_zero_without_taa_and_delta_resets() {
        let mut j = Jitter::default();
        let a = j.current(true, 8);
        assert_ne!(a, Vec2::ZERO);
        assert_eq!(
            j.delta(a, true),
            Vec2::ZERO,
            "no previous jitter after a reset"
        );
        j.commit(a);
        let b = j.current(true, 8);
        assert_ne!(a, b);
        assert_eq!(j.delta(b, false), b - a);
        j.commit(b);
        let c = j.current(false, 8);
        assert_eq!(c, Vec2::ZERO);
        assert_eq!(
            j.delta(c, false),
            -b,
            "switching jitter off is a jitter change too"
        );
    }

    #[test]
    fn render_size_follows_the_scale() {
        let out = vk::Extent2D {
            width: 1001,
            height: 563,
        };
        let s = |render_scale| PostSettings {
            render_scale,
            ..PostSettings::default()
        };
        assert_eq!(render_size(out, &s(1.0)), out);
        assert_eq!(
            render_size(out, &s(0.67)),
            vk::Extent2D {
                width: 671,
                height: 377
            }
        );
    }
}
