//! The egui raster pass: draws the editor GUI on top of everything else, straight into the
//! swapchain image (feature `egui`).
//!
//! It is the overlay pass (`overlay_pass.rs`, `docs/learn/08`) grown up. Differences:
//!
//! - **Many textures, changing at runtime.** The overlay has one font atlas uploaded once.
//!   egui creates, patches and frees textures whenever it likes (see `egui_textures.rs`),
//!   so each texture gets its own image + descriptor set, uploads are recorded into the
//!   frame's command buffer (no blocking `one_time_submit`), and old textures are
//!   destroyed only once the GPU is done with them (per-slot retire lists).
//! - **Indexed meshes with a clip rectangle each.** egui sends meshes, each with its own
//!   texture and *clip rect* (a scroll area must not draw outside itself). We concatenate
//!   them into one vertex and one index buffer per frame, and record one
//!   `vkCmdDrawIndexed` per mesh with its *scissor* rectangle set first.
//! - **Premultiplied alpha.** egui colors are premultiplied (`rgb` already multiplied by
//!   `a`), so blending is `src + dst * (1 - src.a)` (`ONE, ONE_MINUS_SRC_ALPHA`), not the
//!   overlay's `src * a + dst * (1 - a)`.
//! - **Gamma-space colors.** See `shaders/egui.frag` for how they meet our sRGB swapchain.
//!
//! The GUI is handed over with [`crate::Renderer::set_egui`] and drawn by the next
//! `render_frame`.

use std::collections::HashMap;

use anyhow::{Context, Result};
use ash::vk;

use crate::dynamic::grown_capacity;
use crate::egui_textures::{
    DrawCall, EguiVertex, RetireQueue, SamplerKey, TextureOp, Wrap, build_draws, image_bytes,
    plan_texture_ops,
};
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation};
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// Initial vertex/index capacity per frame slot; grown on demand.
const INITIAL_VERTICES: u32 = 16 * 1024;
const INITIAL_INDICES: u32 = 32 * 1024;
/// Descriptor sets available (one per live texture, plus retired ones not yet freed). egui
/// uses a handful; images shown in the GUI would add more.
const MAX_TEXTURES: u32 = 256;

/// Push constants of both egui shaders (16 bytes).
struct EguiPushConstants {
    screen_size_points: [f32; 2],
    output_linear: u32,
}

impl EguiPushConstants {
    const SIZE: u32 = 16;

    fn to_bytes(&self) -> [u8; 16] {
        let mut bytes = [0_u8; 16];
        bytes[0..4].copy_from_slice(&self.screen_size_points[0].to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.screen_size_points[1].to_ne_bytes());
        bytes[8..12].copy_from_slice(&self.output_linear.to_ne_bytes());
        bytes
    }
}

/// A texture on the GPU: the image, the descriptor set pointing at it, its size.
struct GpuTexture {
    image: Image,
    set: vk::DescriptorSet,
    size: [u32; 2],
}

/// A pixel upload waiting to be recorded into a command buffer.
struct Upload {
    staging: Buffer,
    image: vk::Image,
    /// Fresh image (UNDEFINED, nothing to wait for) or a patch of a texture in use.
    fresh: bool,
    offset: [u32; 2],
    size: [u32; 2],
}

/// Retired GPU objects: destroyed once their frame slot's fence has been waited on.
enum Garbage {
    Texture(GpuTexture),
    Staging(Buffer),
}

/// One frame slot's geometry buffers.
struct FrameGeometry {
    vertices: Buffer,
    vertex_capacity: u32,
    indices: Buffer,
    index_capacity: u32,
}

/// What the app handed over for the next frame.
#[derive(Default)]
struct PendingUi {
    /// Accumulated (never dropped) until a frame consumes it.
    textures: egui::TexturesDelta,
    primitives: Vec<egui::ClippedPrimitive>,
    pixels_per_point: f32,
}

pub struct EguiPass {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    samplers: HashMap<SamplerKey, vk::Sampler>,
    color_format: vk::Format,
    textures: HashMap<egui::TextureId, GpuTexture>,
    uploads: Vec<Upload>,
    garbage: RetireQueue<Garbage>,
    frames: Vec<FrameGeometry>,
    pending: PendingUi,
    /// This frame's draw list (rebuilt in `prepare`), and reused CPU buffers.
    draws: Vec<DrawCall>,
    cpu_vertices: Vec<EguiVertex>,
    cpu_indices: Vec<u32>,
    /// Screen size in points for this frame's push constants.
    screen_points: [f32; 2],
    /// Texture ids already warned about (draws with unknown textures are skipped).
    warned: std::collections::HashSet<egui::TextureId>,
}

impl EguiPass {
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        frames_in_flight: usize,
        color_format: vk::Format,
    ) -> Result<Self> {
        let d = &device.device;
        let frames = (0..frames_in_flight)
            .map(|f| create_geometry(device, allocator, f, INITIAL_VERTICES, INITIAL_INDICES))
            .collect::<Result<Vec<_>>>()?;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            pool: vk::DescriptorPool::null(),
            samplers: HashMap::new(),
            color_format,
            textures: HashMap::new(),
            uploads: Vec::new(),
            garbage: RetireQueue::new(frames_in_flight),
            frames,
            pending: PendingUi {
                pixels_per_point: 1.0,
                ..PendingUi::default()
            },
            draws: Vec::new(),
            cpu_vertices: Vec::new(),
            cpu_indices: Vec::new(),
            screen_points: [1.0, 1.0],
            warned: std::collections::HashSet::new(),
        };
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let push_ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(EguiPushConstants::SIZE)];
        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(MAX_TEXTURES)];
        // SAFETY: valid device and create infos; every handle is stored in `this` at once
        // so `Drop` cleans up after a later failure (null handles are ignored).
        unsafe {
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
            // FREE_DESCRIPTOR_SET: textures come and go, so individual sets must be
            // returnable to the pool (without the flag only a whole-pool reset frees them).
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(MAX_TEXTURES)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
        }
        this.pipeline = create_pipeline(d, this.pipeline_layout, color_format)?;
        Ok(this)
    }

    /// Rebuild the pipeline for a new swapchain format. Only call while the device is idle.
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

    /// Store the GUI for the next frame. Texture changes accumulate until a frame is
    /// actually rendered (a minimized window renders nothing, but egui keeps sending
    /// deltas that must not get lost); the meshes are simply replaced.
    pub fn set_frame(
        &mut self,
        textures: egui::TexturesDelta,
        primitives: Vec<egui::ClippedPrimitive>,
        pixels_per_point: f32,
    ) {
        self.pending.textures.append(textures);
        self.pending.primitives = primitives;
        self.pending.pixels_per_point = pixels_per_point.max(0.01);
    }

    /// CPU work for frame slot `frame`, right after its fence wait: destroy what that slot
    /// retired, apply pending texture changes (create images, fill staging buffers), and
    /// write this frame's vertices and indices.
    pub fn prepare(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        frame: usize,
        extent: vk::Extent2D,
    ) -> Result<()> {
        for garbage in self.garbage.collect(frame) {
            self.destroy(garbage);
        }
        self.apply_textures(device, allocator, frame)?;

        let ppp = self.pending.pixels_per_point;
        self.screen_points = [extent.width as f32 / ppp, extent.height as f32 / ppp];
        build_draws(
            &self.pending.primitives,
            ppp,
            [extent.width, extent.height],
            &mut self.cpu_vertices,
            &mut self.cpu_indices,
            &mut self.draws,
        );
        let vertex_count = u32::try_from(self.cpu_vertices.len())?;
        let index_count = u32::try_from(self.cpu_indices.len())?;
        let geo = &mut self.frames[frame];
        if vertex_count > geo.vertex_capacity || index_count > geo.index_capacity {
            let v = grown_capacity(vertex_count, geo.vertex_capacity);
            let i = grown_capacity(index_count, geo.index_capacity);
            // The fence wait proved the GPU is done with this slot's old buffers.
            *geo = create_geometry(device, allocator, frame, v, i)?;
        }
        geo.vertices.write(0, &self.cpu_vertices)?;
        geo.indices.write(0, &self.cpu_indices)?;
        Ok(())
    }

    fn apply_textures(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        frame: usize,
    ) -> Result<()> {
        let delta = std::mem::take(&mut self.pending.textures);
        if delta.set.is_empty() && delta.free.is_empty() {
            return Ok(());
        }
        let known: HashMap<egui::TextureId, [u32; 2]> =
            self.textures.iter().map(|(id, t)| (*id, t.size)).collect();
        let ops = plan_texture_ops(&delta, &known);
        for (i, op) in ops.into_iter().enumerate() {
            match op {
                None => {}
                Some(TextureOp::Create {
                    id,
                    width,
                    height,
                    sampler,
                }) => {
                    let pixels = image_bytes(&delta.set[i].1.image);
                    let texture =
                        self.create_texture(device, allocator, [width, height], sampler)?;
                    self.queue_upload(
                        device,
                        allocator,
                        &texture,
                        true,
                        [0, 0],
                        [width, height],
                        &pixels,
                    )?;
                    if let Some(old) = self.textures.insert(id, texture) {
                        // The previous frame may still sample it: destroy it later.
                        self.garbage.retire(frame, Garbage::Texture(old));
                    }
                }
                Some(TextureOp::Update {
                    id,
                    x,
                    y,
                    width,
                    height,
                }) => {
                    let pixels = image_bytes(&delta.set[i].1.image);
                    // `plan_texture_ops` only returns updates of textures that exist.
                    let Some(texture) = self.textures.remove(&id) else {
                        continue;
                    };
                    let result = self.queue_upload(
                        device,
                        allocator,
                        &texture,
                        false,
                        [x, y],
                        [width, height],
                        &pixels,
                    );
                    self.textures.insert(id, texture);
                    result?;
                }
                Some(TextureOp::Free { id }) => {
                    if let Some(old) = self.textures.remove(&id) {
                        self.garbage.retire(frame, Garbage::Texture(old));
                    }
                }
            }
        }
        Ok(())
    }

    fn create_texture(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        size: [u32; 2],
        sampler: SamplerKey,
    ) -> Result<GpuTexture> {
        let extent = vk::Extent2D {
            width: size[0].max(1),
            height: size[1].max(1),
        };
        // UNORM, not SRGB: egui's texels are gamma values and its shader math expects
        // them unchanged (see shaders/egui.frag). Sampling RGBA8 UNORM with linear
        // filtering is mandatory in Vulkan, no format check needed.
        let image = Image::new_2d(
            device,
            allocator,
            "egui texture",
            extent,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        let sampler = self.sampler(sampler)?;
        let set_layouts = [self.set_layout];
        // SAFETY: the pool and layout are valid; the pool allows freeing single sets.
        let set = unsafe {
            self.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.pool)
                    .set_layouts(&set_layouts),
            )
        }
        .context("out of egui descriptor sets (too many textures)")?[0];
        let image_info = [vk::DescriptorImageInfo::default()
            .sampler(sampler)
            .image_view(image.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = [vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image_info)];
        // SAFETY: the set is fresh (not used by any command buffer); view and sampler
        // live at least as long as the set (both are destroyed after it is freed).
        unsafe { self.device.update_descriptor_sets(&write, &[]) };
        Ok(GpuTexture { image, set, size })
    }

    /// The shared sampler for `key`, created on first use.
    fn sampler(&mut self, key: SamplerKey) -> Result<vk::Sampler> {
        if let Some(s) = self.samplers.get(&key) {
            return Ok(*s);
        }
        let filter = |linear: bool| {
            if linear {
                vk::Filter::LINEAR
            } else {
                vk::Filter::NEAREST
            }
        };
        let address = match key.wrap {
            Wrap::Clamp => vk::SamplerAddressMode::CLAMP_TO_EDGE,
            Wrap::Repeat => vk::SamplerAddressMode::REPEAT,
            Wrap::Mirror => vk::SamplerAddressMode::MIRRORED_REPEAT,
        };
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(filter(key.mag_linear))
            .min_filter(filter(key.min_linear))
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(address)
            .address_mode_v(address)
            .address_mode_w(address)
            .max_lod(0.0);
        // SAFETY: valid device and create info.
        let sampler = unsafe { self.device.create_sampler(&info, None) }?;
        self.samplers.insert(key, sampler);
        Ok(sampler)
    }

    /// Copy `pixels` into a staging buffer; the copy into the image is recorded by
    /// [`EguiPass::record_uploads`].
    #[allow(clippy::too_many_arguments)]
    fn queue_upload(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        texture: &GpuTexture,
        fresh: bool,
        offset: [u32; 2],
        size: [u32; 2],
        pixels: &[u8],
    ) -> Result<()> {
        if size[0] == 0 || size[1] == 0 {
            return Ok(());
        }
        let mut staging = Buffer::new(
            device,
            allocator,
            "egui texture upload (staging)",
            pixels.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
            MemoryLocation::CpuToGpu,
        )?;
        staging.write(0, pixels)?;
        self.uploads.push(Upload {
            staging,
            image: texture.image.image,
            fresh,
            offset,
            size,
        });
        Ok(())
    }

    /// Record the pending texture uploads into `cmd` (before the GUI draw). Their staging
    /// buffers are retired into slot `frame`.
    ///
    /// Uploads are kept until recorded: if a frame gives up after `prepare` (swapchain out
    /// of date) they are simply recorded by the next one.
    pub fn record_uploads(&mut self, cmd: vk::CommandBuffer, frame: usize) {
        for up in std::mem::take(&mut self.uploads) {
            // Before the copy: the image must be TRANSFER_DST. A fresh image has nothing
            // to wait for (UNDEFINED, contents discarded). A patched one may be read by
            // the fragment shader of an earlier frame still running on the queue: that is
            // a write-after-read hazard, so wait for FRAGMENT_SHADER (an execution
            // dependency; reads need no memory to be made visible). A barrier's first
            // scope covers *all* earlier commands on the queue, earlier submissions too.
            let (old_layout, src_stage) = if up.fresh {
                (vk::ImageLayout::UNDEFINED, vk::PipelineStageFlags2::NONE)
            } else {
                (
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::PipelineStageFlags2::FRAGMENT_SHADER,
                )
            };
            let to_dst = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(src_stage)
                .src_access_mask(vk::AccessFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(old_layout)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(up.image)
                .subresource_range(color_subresource_range())];
            let region = [vk::BufferImageCopy::default()
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .layer_count(1),
                )
                .image_offset(vk::Offset3D {
                    x: up.offset[0] as i32,
                    y: up.offset[1] as i32,
                    z: 0,
                })
                .image_extent(vk::Extent3D {
                    width: up.size[0],
                    height: up.size[1],
                    depth: 1,
                })];
            // After: back to SHADER_READ_ONLY, with the copy's writes visible to the
            // fragment shader that samples it later in this command buffer.
            let to_read = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(up.image)
                .subresource_range(color_subresource_range())];
            // SAFETY: `cmd` is recording outside a rendering scope. The image is alive
            // (textures are only destroyed through the retire queue, after this frame's
            // fence), and so is the staging buffer (retired into this slot right below).
            // The region lies inside the image (checked by `plan_texture_ops`) and the
            // buffer holds exactly width * height RGBA8 texels.
            unsafe {
                self.device.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_dst),
                );
                self.device.cmd_copy_buffer_to_image(
                    cmd,
                    up.staging.buffer,
                    up.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &region,
                );
                self.device.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&to_read),
                );
            }
            self.garbage.retire(frame, Garbage::Staging(up.staging));
        }
    }

    /// Whether this frame has anything to draw (after `prepare`).
    pub fn has_draws(&self) -> bool {
        !self.draws.is_empty()
    }

    /// Record the GUI draw into `target` (the swapchain image's view, in
    /// `COLOR_ATTACHMENT_OPTIMAL` with earlier writes visible to color attachment access).
    pub fn record_draw(
        &mut self,
        cmd: vk::CommandBuffer,
        frame: usize,
        target: vk::ImageView,
        extent: vk::Extent2D,
    ) {
        if self.draws.is_empty() {
            return;
        }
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
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let push = EguiPushConstants {
            screen_size_points: self.screen_points,
            output_linear: u32::from(is_srgb(self.color_format)),
        }
        .to_bytes();
        let geo = &self.frames[frame];
        let d = &self.device;
        // SAFETY: `cmd` is recording outside any rendering scope; the target view,
        // pipeline (built for its format), geometry buffers (written by `prepare` for this
        // slot) and every bound descriptor set stay alive until this frame's fence.
        unsafe {
            d.cmd_begin_rendering(cmd, &rendering);
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(cmd, 0, &viewport);
            d.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                &push,
            );
            d.cmd_bind_vertex_buffers(cmd, 0, &[geo.vertices.buffer], &[0]);
            d.cmd_bind_index_buffer(cmd, geo.indices.buffer, 0, vk::IndexType::UINT32);
        }
        for draw in &self.draws {
            let Some(texture) = self.textures.get(&draw.texture) else {
                if self.warned.insert(draw.texture) {
                    log::warn!(
                        "egui: mesh uses unknown texture {:?}; skipped",
                        draw.texture
                    );
                }
                continue;
            };
            let scissor = [vk::Rect2D {
                offset: vk::Offset2D {
                    x: draw.scissor[0] as i32,
                    y: draw.scissor[1] as i32,
                },
                extent: vk::Extent2D {
                    width: draw.scissor[2],
                    height: draw.scissor[3],
                },
            }];
            // SAFETY: inside the rendering scope begun above; the set is alive (see
            // above); indices and vertex offset address the ranges `prepare` wrote.
            unsafe {
                d.cmd_set_scissor(cmd, 0, &scissor);
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[texture.set],
                    &[],
                );
                d.cmd_draw_indexed(
                    cmd,
                    draw.index_count,
                    1,
                    draw.first_index,
                    draw.vertex_offset,
                    0,
                );
            }
        }
        // SAFETY: closes the rendering scope begun above.
        unsafe { d.cmd_end_rendering(cmd) };
    }

    fn destroy(&self, garbage: Garbage) {
        match garbage {
            Garbage::Texture(t) => {
                // SAFETY: the set came from our pool (created with FREE_DESCRIPTOR_SET)
                // and no pending command buffer uses it (its slot's fence was waited on,
                // or the device is idle at shutdown).
                if let Err(e) = unsafe { self.device.free_descriptor_sets(self.pool, &[t.set]) } {
                    log::warn!("vkFreeDescriptorSets failed: {e}");
                }
                drop(t.image);
            }
            Garbage::Staging(b) => drop(b),
        }
    }
}

impl Drop for EguiPass {
    fn drop(&mut self) {
        // The Renderer waits for the device to be idle before dropping us.
        for g in self.garbage.drain_all() {
            self.destroy(g);
        }
        self.uploads.clear();
        // Destroying the pool frees every set still allocated from it; images drop below.
        self.textures.clear();
        // SAFETY: the device is idle; null handles (failed construction) are ignored.
        unsafe {
            for (_, s) in self.samplers.drain() {
                self.device.destroy_sampler(s, None);
            }
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

fn is_srgb(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

fn create_geometry(
    device: &Device,
    allocator: &GpuAllocator,
    slot: usize,
    vertex_capacity: u32,
    index_capacity: u32,
) -> Result<FrameGeometry> {
    // CpuToGpu like the overlay: rewritten every frame, read once by the GPU.
    let vertices = Buffer::new(
        device,
        allocator,
        &format!("egui vertices frame {slot}"),
        u64::from(vertex_capacity) * size_of::<EguiVertex>() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER,
        MemoryLocation::CpuToGpu,
    )?;
    let indices = Buffer::new(
        device,
        allocator,
        &format!("egui indices frame {slot}"),
        u64::from(index_capacity) * 4,
        vk::BufferUsageFlags::INDEX_BUFFER,
        MemoryLocation::CpuToGpu,
    )?;
    Ok(FrameGeometry {
        vertices,
        vertex_capacity,
        indices,
        index_capacity,
    })
}

fn create_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    color_format: vk::Format,
) -> Result<vk::Pipeline> {
    let vert = shader::create_module(device, shader::EGUI_VERT, "egui.vert")?;
    let frag = match shader::create_module(device, shader::EGUI_FRAG, "egui.frag") {
        Ok(m) => m,
        Err(e) => {
            // SAFETY: just created, used by nothing.
            unsafe { device.destroy_shader_module(vert, None) };
            return Err(e);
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
    let bindings = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(size_of::<EguiVertex>() as u32)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let attributes = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(8),
        // Four bytes read as four 0..1 floats ("normalized"): byte / 255.
        vk::VertexInputAttributeDescription::default()
            .location(2)
            .binding(0)
            .format(vk::Format::R8G8B8A8_UNORM)
            .offset(16),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bindings)
        .vertex_attribute_descriptions(&attributes);
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    // egui does not keep a consistent winding order: no culling.
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Premultiplied alpha "over": out = src + dst * (1 - src.a). The destination alpha is
    // kept (the window is opaque).
    let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ZERO)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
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
        .context("failed to create the egui graphics pipeline")?;
    Ok(pipelines[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_constants_layout() {
        let bytes = EguiPushConstants {
            screen_size_points: [800.0, 600.0],
            output_linear: 1,
        }
        .to_bytes();
        assert_eq!(f32::from_ne_bytes(bytes[0..4].try_into().unwrap()), 800.0);
        assert_eq!(f32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 600.0);
        assert_eq!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 1);
    }
}
