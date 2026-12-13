//! The overlay raster pass: draws an [`Overlay`](crate::Overlay)'s triangles on top of the
//! finished frame, directly into the swapchain image.
//!
//! This is the engine's first **graphics pipeline** (everything else is compute + ray
//! queries). Rasterization is the opposite of ray tracing: instead of "for each pixel, find
//! the triangle", it is "for each triangle, find the pixels it covers". The fixed-function
//! hardware does the finding; we supply two small programs:
//! - the **vertex shader** (`shaders/overlay.vert`) runs once per vertex and says where it
//!   lands on screen;
//! - the **fragment shader** (`shaders/overlay.frag`) runs once per covered pixel and says
//!   what color it gets.
//!
//! Everything between and around them is fixed state baked into the pipeline object at
//! creation: vertex buffer layout, triangle assembly, culling, blending, the attachment
//! format. Creating a pipeline compiles all of it into GPU code, so we do it once.
//!
//! Objects owned here:
//! - the font **atlas** (`R8_UNORM` image, uploaded once) and a **sampler** (nearest);
//! - one descriptor set pointing at them (never rewritten, so one is shared by all frames);
//! - the pipeline layout (that set + a 16-byte push constant range) and the pipeline;
//! - one host-visible **vertex buffer per frame in flight**, rewritten each frame (the CPU
//!   writes frame N+1's vertices while the GPU may still read frame N's), grown on demand.
//!
//! We render with **dynamic rendering** (`vkCmdBeginRendering`, core in Vulkan 1.3): no
//! `VkRenderPass`/`VkFramebuffer` objects, just "draw into this image view" at record
//! time. The pipeline only needs to know the attachment *format* up front.
//!
//! See `docs/learn/08-overlay-and-hud.md`.

use anyhow::{Context, Result};
use ash::vk;

use crate::dynamic::grown_capacity;
use crate::font;
use crate::overlay::OverlayVertex;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation, one_time_submit};
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// Vertex capacity each frame's buffer starts with: 1024 quads (32 bytes x 6 x 1024 =
/// 192 KiB), far more than a HUD needs; larger overlays grow it.
const INITIAL_VERTEX_CAPACITY: u32 = 6 * 1024;

/// Push constants shared by both overlay shaders (`PushConstants` in GLSL). std430-style
/// layout: vec2 at 0, uint at 8, padded to 16 bytes.
struct OverlayPushConstants {
    screen_size: [f32; 2],
    encode_srgb: u32,
}

impl OverlayPushConstants {
    const SIZE: u32 = 16;

    fn to_bytes(&self) -> [u8; 16] {
        let mut bytes = [0_u8; 16];
        bytes[0..4].copy_from_slice(&self.screen_size[0].to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.screen_size[1].to_ne_bytes());
        bytes[8..12].copy_from_slice(&self.encode_srgb.to_ne_bytes());
        bytes
    }
}

/// One frame slot's vertex buffer and how many vertices it holds this frame.
struct FrameVertices {
    buffer: Buffer,
    capacity: u32,
    count: u32,
}

pub struct OverlayPass {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    /// Format the pipeline was built for (the swapchain's). Rebuilt if it ever changes.
    color_format: vk::Format,
    /// Dropped after `Drop::drop` (struct fields drop after it), i.e. after the raw
    /// handles above: fine, nothing references the image or buffers by then.
    atlas: Image,
    frames: Vec<FrameVertices>,
}

impl OverlayPass {
    /// Create the pass for a `color_format` render target: upload the font atlas (blocks
    /// briefly), create the sampler, descriptor set, pipeline and per-frame buffers.
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        frames_in_flight: usize,
        color_format: vk::Format,
    ) -> Result<Self> {
        let d = &device.device;
        let atlas = upload_atlas(device, allocator)?;
        let frames = (0..frames_in_flight)
            .map(|f| create_frame_vertices(device, allocator, f, INITIAL_VERTEX_CAPACITY))
            .collect::<Result<Vec<_>>>()?;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            sampler: vk::Sampler::null(),
            color_format,
            atlas,
            frames,
        };

        // The sampler: *how* the shader reads the texture. NEAREST = take the single
        // closest texel, no blending between neighbours (LINEAR would blur the font).
        // CLAMP_TO_EDGE: never wrap around to the other side of the atlas.
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::NEAREST)
            .min_filter(vk::Filter::NEAREST)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .max_lod(0.0);
        // One binding: a *combined image sampler* (image view + sampler in one
        // descriptor), read by the fragment shader.
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        // Both stages read the push constants (screen size in the vertex shader, the sRGB
        // flag in the fragment shader), so one range visible to both.
        let push_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(OverlayPushConstants::SIZE)];
        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)];
        // SAFETY: valid device and create infos. Every handle is stored in `this` right
        // away, so `Drop` destroys it if a later step fails (null handles are ignored).
        unsafe {
            this.sampler = d.create_sampler(&sampler_info, None)?;
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let set_layouts = [this.set_layout];
            this.pipeline_layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push_ranges),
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
                    .set_layouts(&set_layouts),
            )?[0];
        }

        // Point the set at the atlas once; it never changes.
        let image_info = [vk::DescriptorImageInfo::default()
            .sampler(this.sampler)
            .image_view(this.atlas.view)
            // The layout the atlas is in whenever the shader reads it (see upload_atlas).
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(this.set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image_info)];
        // SAFETY: the set is fresh (not in use); sampler and view are valid and live as
        // long as `this`.
        unsafe { d.update_descriptor_sets(&write, &[]) };

        this.pipeline = create_pipeline(d, this.pipeline_layout, color_format)?;
        Ok(this)
    }

    /// Make sure the pipeline matches the swapchain's `format` (rebuilding it if the new
    /// swapchain picked another one). Only call while the device is idle.
    pub fn set_color_format(&mut self, format: vk::Format) -> Result<()> {
        if format == self.color_format {
            return Ok(());
        }
        let pipeline = create_pipeline(&self.device, self.pipeline_layout, format)?;
        // SAFETY: the caller guarantees the device is idle, so the old pipeline is unused.
        unsafe { self.device.destroy_pipeline(self.pipeline, None) };
        self.pipeline = pipeline;
        self.color_format = format;
        Ok(())
    }

    /// Copy `vertices` into frame slot `frame`'s vertex buffer (growing it if needed).
    /// Only call right after waiting on that slot's fence: the GPU must be done with the
    /// buffer's previous contents.
    pub fn prepare(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        frame: usize,
        vertices: &[OverlayVertex],
    ) -> Result<()> {
        let needed = u32::try_from(vertices.len()).context("overlay has too many vertices")?;
        let slot = &mut self.frames[frame];
        if needed > slot.capacity {
            let capacity = grown_capacity(needed, INITIAL_VERTEX_CAPACITY);
            log::info!(
                "Growing overlay vertex buffer of frame slot {frame} to {capacity} vertices"
            );
            // Dropping the old buffer is safe: the fence wait proved the GPU is done.
            *slot = create_frame_vertices(device, allocator, frame, capacity)?;
        }
        slot.buffer.write(0, vertices)?;
        slot.count = needed;
        Ok(())
    }

    /// Record the overlay draw for frame slot `frame` into `target` (the swapchain image's
    /// view), which must be in `COLOR_ATTACHMENT_OPTIMAL` with its earlier writes made
    /// visible to the color attachment stage. Does nothing if the overlay is empty.
    pub fn record(
        &self,
        cmd: vk::CommandBuffer,
        frame: usize,
        target: vk::ImageView,
        extent: vk::Extent2D,
    ) {
        let slot = &self.frames[frame];
        if slot.count == 0 {
            return;
        }
        // LOAD: keep what is already in the image (the ray traced frame) and draw on top.
        // (CLEAR would wipe it; DONT_CARE would allow the GPU to give us garbage.)
        // STORE: keep our result, it is about to be presented.
        let attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(target)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent,
        };
        let rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&attachments);
        // The viewport maps NDC (-1..1) to pixels; the scissor discards pixels outside a
        // rectangle. Both are *dynamic state* (set here, not baked in the pipeline), so
        // a window resize does not need a new pipeline.
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let push = OverlayPushConstants {
            screen_size: [extent.width as f32, extent.height as f32],
            encode_srgb: u32::from(!is_srgb(self.color_format)),
        }
        .to_bytes();
        let d = &self.device;
        // SAFETY: `cmd` is recording outside any rendering scope; the target view, the
        // pipeline (built for the target's format), the set and the vertex buffer are
        // valid and stay alive until this frame's fence signals; `count` vertices were
        // written into the buffer by `prepare` for this slot.
        unsafe {
            d.cmd_begin_rendering(cmd, &rendering);
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(cmd, 0, &viewport);
            d.cmd_set_scissor(cmd, 0, &[area]);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.set],
                &[],
            );
            d.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                &push,
            );
            d.cmd_bind_vertex_buffers(cmd, 0, &[slot.buffer.buffer], &[0]);
            // Non-indexed: every 3 consecutive vertices form one triangle.
            d.cmd_draw(cmd, slot.count, 1, 0, 0);
            d.cmd_end_rendering(cmd);
        }
    }

    /// Whether frame slot `frame` has anything to draw (set by [`OverlayPass::prepare`]).
    pub fn has_vertices(&self, frame: usize) -> bool {
        self.frames[frame].count > 0
    }
}

impl Drop for OverlayPass {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. Destroying
        // the pool frees its set. Null handles (failed construction) are ignored.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
        }
    }
}

/// Whether writes to `format` go through the hardware's linear -> sRGB encoding.
fn is_srgb(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

fn create_frame_vertices(
    device: &Device,
    allocator: &GpuAllocator,
    slot: usize,
    capacity: u32,
) -> Result<FrameVertices> {
    let size = u64::from(capacity) * size_of::<OverlayVertex>() as u64;
    // CpuToGpu: rewritten by the CPU every frame and read once by the GPU. Small enough
    // that reading it straight over PCIe beats a staging copy into VRAM.
    let buffer = Buffer::new(
        device,
        allocator,
        &format!("overlay vertices frame {slot}"),
        size,
        vk::BufferUsageFlags::VERTEX_BUFFER,
        MemoryLocation::CpuToGpu,
    )?;
    Ok(FrameVertices {
        buffer,
        capacity,
        count: 0,
    })
}

/// Create the font atlas texture and fill it from `font::atlas_pixels` through a staging
/// buffer (GPU-only memory is not CPU-writable). Blocks until the upload is done.
fn upload_atlas(device: &Device, allocator: &GpuAllocator) -> Result<Image> {
    let pixels = font::atlas_pixels();
    let mut staging = Buffer::new(
        device,
        allocator,
        "font atlas (staging)",
        pixels.len() as u64,
        vk::BufferUsageFlags::TRANSFER_SRC,
        MemoryLocation::CpuToGpu,
    )?;
    staging.write(0, &pixels)?;
    let extent = vk::Extent2D {
        width: font::ATLAS_WIDTH,
        height: font::ATLAS_HEIGHT,
    };
    // R8_UNORM: one 8-bit channel read as 0.0..1.0 (byte / 255). Ink coverage is a
    // fraction, not a color, so no sRGB decoding must be applied to it. Support for
    // sampling R8_UNORM is mandatory in Vulkan, no format check needed.
    let atlas = Image::new_2d(
        device,
        allocator,
        "font atlas",
        extent,
        vk::Format::R8_UNORM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
    )?;

    one_time_submit(device, |cmd| {
        let d = &device.device;
        // UNDEFINED -> TRANSFER_DST before the copy. Nothing came before (fresh image), so
        // no source stage to wait for.
        let to_dst = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::NONE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(atlas.image)
            .subresource_range(color_subresource_range())];
        let region = [vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: 1,
            })];
        // TRANSFER_DST -> SHADER_READ_ONLY for good, making the copy's writes visible to
        // fragment shader reads. Barriers order *all later commands on the queue*, so this
        // also covers every future frame's overlay draw, in later submissions.
        let to_read = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(atlas.image)
            .subresource_range(color_subresource_range())];
        // SAFETY: `cmd` is recording; the staging buffer and atlas outlive the submission
        // (one_time_submit waits for it); the region fits both.
        unsafe {
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_dst),
            );
            d.cmd_copy_buffer_to_image(
                cmd,
                staging.buffer,
                atlas.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&to_read),
            );
        }
    })
    .context("failed to upload the font atlas")?;
    // The submission finished, so the staging buffer can go now.
    drop(staging);
    Ok(atlas)
}

/// Build the overlay graphics pipeline for render targets of `color_format`.
fn create_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    color_format: vk::Format,
) -> Result<vk::Pipeline> {
    let vert = shader::create_module(device, shader::OVERLAY_VERT, "overlay.vert")?;
    let frag = match shader::create_module(device, shader::OVERLAY_FRAG, "overlay.frag") {
        Ok(module) => module,
        Err(err) => {
            // SAFETY: the module was just created and is used by nothing.
            unsafe { device.destroy_shader_module(vert, None) };
            return Err(err);
        }
    };
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vert)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag)
            .name(c"main"),
    ];

    // Vertex input: one buffer (binding 0), one `OverlayVertex` (32 bytes) per vertex,
    // split into three attributes matching `layout(location = N) in` in overlay.vert.
    let stride = u32::try_from(size_of::<OverlayVertex>())?;
    let bindings = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(stride)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let attributes = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0), // pos
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(8), // uv
        vk::VertexInputAttributeDescription::default()
            .location(2)
            .binding(0)
            .format(vk::Format::R32G32B32A32_SFLOAT)
            .offset(16), // color
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bindings)
        .vertex_attribute_descriptions(&attributes);
    // Every 3 vertices make an independent triangle.
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    // Counts only; the actual viewport/scissor are dynamic (set in `record`).
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    // No culling: a 2D quad's winding depends on how it was built (a line from right to
    // left flips it), and there is no "back side" worth skipping in a HUD.
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Classic "over" alpha blending on color: out = src * src.a + dst * (1 - src.a).
    // Alpha channel: keep the destination's (the window is opaque; the value is unused).
    let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ZERO)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    // Dynamic rendering: instead of a VkRenderPass, tell the pipeline the attachment
    // formats it will draw into (one color attachment, no depth).
    let color_formats = [color_format];
    let mut rendering =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_formats);

    let info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .push_next(&mut rendering)];
    // SAFETY: all referenced state lives until the call returns; modules and layout are
    // valid and match the shaders' interfaces.
    let result =
        unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &info, None) };
    // SAFETY: modules are only needed during pipeline creation, which is over.
    unsafe {
        device.destroy_shader_module(vert, None);
        device.destroy_shader_module(frag, None);
    }
    let pipelines = result
        .map_err(|(_, err)| err)
        .context("failed to create the overlay graphics pipeline")?;
    Ok(pipelines[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_layout() {
        let bytes = OverlayPushConstants {
            screen_size: [1280.0, 720.0],
            encode_srgb: 1,
        }
        .to_bytes();
        assert_eq!(bytes.len(), OverlayPushConstants::SIZE as usize);
        assert_eq!(f32::from_ne_bytes(bytes[0..4].try_into().unwrap()), 1280.0);
        assert_eq!(f32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 720.0);
        assert_eq!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 1);
    }

    #[test]
    fn vertex_layout_matches_attributes() {
        // The pipeline's attribute offsets (0, 8, 16) and stride (32) assume this layout.
        assert_eq!(size_of::<OverlayVertex>(), 32);
        assert_eq!(std::mem::offset_of!(OverlayVertex, pos), 0);
        assert_eq!(std::mem::offset_of!(OverlayVertex, uv), 8);
        assert_eq!(std::mem::offset_of!(OverlayVertex, color), 16);
    }

    #[test]
    fn srgb_formats() {
        assert!(is_srgb(vk::Format::B8G8R8A8_SRGB));
        assert!(!is_srgb(vk::Format::B8G8R8A8_UNORM));
    }
}
