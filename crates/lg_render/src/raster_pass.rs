//! The hybrid renderer's raster pass (`PrimaryVisibility::Raster`, docs/learn/18): the
//! GPU's rasterizer answers "which triangle does this pixel see?" for every mesh instance
//! of the frame, writing the *visibility buffer* (instance id + 1, triangle index per
//! pixel). The shading pass (`hybrid_shade.comp`, the same code as `rt_scene.comp`)
//! then reads it instead of tracing a primary ray, and still traces shadow rays.
//!
//! **Why rasterize primary visibility at all?** The camera's rays all start at one point
//! and go through a regular grid: exactly the case a rasterizer is built for. It walks
//! triangles, not pixels, needs no acceleration structure traversal per pixel, and gets
//! early depth rejection for free. Rays shine where rasterization cannot go (shadows
//! toward area lights, reflections): so we keep them for that.
//!
//! **Dynamic rendering** (Vulkan 1.3): no `VkRenderPass`/`VkFramebuffer` objects; the
//! attachments are named when recording (`cmd_begin_rendering`), like the overlay and
//! egui passes do.
//!
//! **One draw per instance**, with the instance's matrix and mesh addresses as push
//! constants, and *vertex pulling* (the vertex shader fetches its own vertices through
//! buffer addresses): no vertex/index buffer bindings, no second copy of the geometry.
//! A few hundred draws cost microseconds of CPU; a GPU-driven indirect draw would be the
//! next step if instance counts grow into the thousands.

use anyhow::{Context, Result};
use ash::vk;
use lg_math::{Mat4, Vec4};

use crate::denoise::pass::{RASTER_DEPTH_FORMAT, VISIBILITY_FORMAT};
use crate::scene::GpuMeshInfo;
use crate::vulkan::device::Device;
use crate::vulkan::shader;
use crate::vulkan::swapchain::color_subresource_range;

/// One draw: an instance of a mesh.
#[derive(Debug, Clone, Copy)]
pub struct RasterDraw {
    /// The instance's object -> world matrix, rows (the TLAS instance's `transform`).
    pub rows: [[f32; 4]; 3],
    /// Its mesh's buffers and material.
    pub mesh: GpuMeshInfo,
    /// Its mesh's index count (3 per triangle).
    pub index_count: u32,
}

/// Push constants of the raster pass (`gbuffer_raster_common.glsl`), 152 bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RasterPush {
    pub view_proj: Mat4,
    pub rows: [[f32; 4]; 3],
    pub position_address: u64,
    pub attribute_address: u64,
    pub index_address: u64,
    pub material_address: u64,
    pub instance_id: u32,
    pub lod_bias: f32,
}

impl RasterPush {
    /// mat4 (64) + 3 vec4 (48) + 4 uvec2 (32) + uint + float.
    pub const SIZE: u32 = 64 + 48 + 32 + 4 + 4;

    /// Serialize in the shader's layout (field by field, no `unsafe` casts).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE as usize);
        for f in self.view_proj.to_cols_array() {
            out.extend(f.to_ne_bytes());
        }
        for f in self.rows.iter().flatten() {
            out.extend(f.to_ne_bytes());
        }
        for a in [
            self.position_address,
            self.attribute_address,
            self.index_address,
            self.material_address,
        ] {
            // uvec2 (low, high): GL_EXT_buffer_reference_uvec2's address encoding.
            out.extend((a as u32).to_ne_bytes());
            out.extend(((a >> 32) as u32).to_ne_bytes());
        }
        out.extend(self.instance_id.to_ne_bytes());
        out.extend(self.lod_bias.to_ne_bytes());
        out
    }
}

/// Turn a standard Vulkan projection (depth 0 at the near plane, 1 at the far plane)
/// into a *reversed-Z* one (1 near, 0 far) by replacing clip z with w - z. x, y and w are
/// untouched, so pixels land exactly where the unreversed matrix (and the ray tracer's
/// `inv_proj`) puts them.
///
/// Why reversed-Z: perspective depth is ~1/distance, so most of the [0, 1] range is spent
/// right in front of the camera. Floats are densest near 0. Reversing puts the dense
/// floats at the far distances, where the 1/z curve is flattest: the two non-linearities
/// roughly cancel and a 32-bit float depth buffer gets nearly uniform relative precision
/// (no z-fighting on distant walls). Only the depth test changes: GREATER, clear to 0.
#[must_use]
pub fn reverse_z(proj: Mat4) -> Mat4 {
    let mut cols = proj.to_cols_array_2d();
    for c in &mut cols {
        c[2] = c[3] - c[2];
    }
    Mat4::from_cols_array_2d(&cols)
}

/// World position from a pixel and its *linear view depth* (what `gb_depth_normal.x`
/// stores): the camera ray through the pixel center (`ndc`, Vulkan NDC: y down) scaled so
/// its forward component is `view_depth`. The CPU reference of what the shading pass
/// does (docs/learn/18, "Reconstructing the position"); `inv_proj` may be jittered, it
/// just has to be the matrix the image was rendered with.
#[must_use]
pub fn world_from_view_depth(
    ndc: lg_math::Vec2,
    view_depth: f32,
    inv_proj: Mat4,
    camera_to_world: Mat4,
) -> lg_math::Vec3 {
    // A point on the ray at any depth (the far plane here), in camera space.
    let p = inv_proj * Vec4::new(ndc.x, ndc.y, 1.0, 1.0);
    let dir = p.truncate() / p.w;
    // Camera looks down -Z: the forward distance of `dir` is -dir.z.
    let cam = dir * (view_depth / -dir.z);
    camera_to_world.transform_point3(cam)
}

/// World position from a pixel and its *hardware depth* (the depth buffer value,
/// reversed-Z): unproject the NDC point (x, y, depth) with the inverse view-projection.
#[must_use]
pub fn world_from_device_depth(
    ndc: lg_math::Vec2,
    depth: f32,
    inv_view_proj: Mat4,
) -> lg_math::Vec3 {
    let p = inv_view_proj * Vec4::new(ndc.x, ndc.y, depth, 1.0);
    p.truncate() / p.w
}

pub struct RasterPass {
    device: ash::Device,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl RasterPass {
    /// `texture_layout`: the bindless texture set (set 0 here), for alpha-tested materials.
    pub fn new(device: &Device, texture_layout: vk::DescriptorSetLayout) -> Result<Self> {
        anyhow::ensure!(
            device.limits.max_push_constants_size >= RasterPush::SIZE,
            "GPU offers only {} bytes of push constants",
            device.limits.max_push_constants_size
        );
        let d = &device.device;
        let mut this = Self {
            device: d.clone(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
        };
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .offset(0)
            .size(RasterPush::SIZE)];
        let layouts = [texture_layout];
        // SAFETY: valid device and create info; stored in `this` at once for `Drop`.
        this.pipeline_layout = unsafe {
            d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&push),
                None,
            )
        }?;
        this.pipeline = create_pipeline(d, this.pipeline_layout)?;
        Ok(this)
    }

    /// Record the visibility pass over the top-left `extent` of the images: clear the
    /// visibility buffer to 0 (sky) and the depth to 0 (reversed-Z far), draw `draws`.
    /// `vis` stays in GENERAL; afterwards it is visible to compute shaders.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        cmd: vk::CommandBuffer,
        textures: vk::DescriptorSet,
        vis: (vk::Image, vk::ImageView),
        depth: (vk::Image, vk::ImageView),
        extent: vk::Extent2D,
        view_proj: Mat4,
        lod_bias: f32,
        draws: &[RasterDraw],
    ) {
        let d = &self.device;
        let depth_range = color_subresource_range().aspect_mask(vk::ImageAspectFlags::DEPTH);
        let before = [
            // Last frame's shading (compute) read it: finish that before overwriting
            // (write-after-read), and order the attachment writes after it.
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_READ)
                .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(vis.0)
                .subresource_range(color_subresource_range()),
            // Depth: the old contents are not needed (cleared), so UNDEFINED -> attachment
            // layout every frame; wait for last frame's depth tests first.
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(
                    vk::PipelineStageFlags2::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags2::LATE_FRAGMENT_TESTS,
                )
                .src_access_mask(vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_WRITE)
                .dst_stage_mask(
                    vk::PipelineStageFlags2::EARLY_FRAGMENT_TESTS
                        | vk::PipelineStageFlags2::LATE_FRAGMENT_TESTS,
                )
                .dst_access_mask(
                    vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_READ
                        | vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_WRITE,
                )
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
                .image(depth.0)
                .subresource_range(depth_range),
        ];
        let after = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .image(vis.0)
            .subresource_range(color_subresource_range())];
        let area = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent,
        };
        let color = [vk::RenderingAttachmentInfo::default()
            .image_view(vis.1)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { uint32: [0; 4] },
            })];
        let depth_attachment = vk::RenderingAttachmentInfo::default()
            .image_view(depth.1)
            .image_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            // Nobody reads the depth afterwards (the shading pass reconstructs positions
            // exactly from the triangle): let tile-based GPUs skip writing it out.
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .clear_value(vk::ClearValue {
                // Reversed-Z: 0 is the far plane.
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 0.0,
                    stencil: 0,
                },
            });
        let rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&color)
            .depth_attachment(&depth_attachment);
        let viewport = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        // SAFETY: `cmd` is recording; images, views, pipeline, layout and set are valid
        // and compatible; the barriers name the layouts the images are in; push constant
        // bytes match the declared range.
        unsafe {
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&before),
            );
            d.cmd_begin_rendering(cmd, &rendering);
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(cmd, 0, &viewport);
            d.cmd_set_scissor(cmd, 0, &[area]);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[textures],
                &[],
            );
            for (i, draw) in draws.iter().enumerate() {
                if draw.index_count == 0 {
                    continue;
                }
                let push = RasterPush {
                    view_proj,
                    rows: draw.rows,
                    position_address: draw.mesh.position_address,
                    attribute_address: draw.mesh.attribute_address,
                    index_address: draw.mesh.index_address,
                    material_address: draw.mesh.material_address,
                    instance_id: i as u32,
                    lod_bias,
                };
                d.cmd_push_constants(
                    cmd,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &push.to_bytes(),
                );
                // Non-indexed: the vertex shader reads the index itself (vertex pulling).
                d.cmd_draw(cmd, draw.index_count, 1, 0, 0);
            }
            d.cmd_end_rendering(cmd);
            d.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&after),
            );
        }
    }
}

impl Drop for RasterPass {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. Null
        // handles (failed construction) are ignored.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
        }
    }
}

fn create_pipeline(device: &ash::Device, layout: vk::PipelineLayout) -> Result<vk::Pipeline> {
    let vert = shader::create_module(device, shader::GBUFFER_RASTER_VERT, "gbuffer_raster.vert")?;
    let frag =
        match shader::create_module(device, shader::GBUFFER_RASTER_FRAG, "gbuffer_raster.frag") {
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
    // No vertex input: vertex pulling (see the module docs).
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    // No culling: the ray tracer sees both faces of every triangle (culling is disabled
    // per TLAS instance), so the rasterizer must too, or the two paths would differ.
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Reversed-Z: nearer = *greater* depth.
    let depth = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::GREATER);
    // Integer attachment: no blending (not allowed for integer formats anyway).
    let blend_attachments = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(false)
        .color_write_mask(vk::ColorComponentFlags::R | vk::ColorComponentFlags::G)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let color_formats = [VISIBILITY_FORMAT];
    let mut rendering = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_formats)
        .depth_attachment_format(RASTER_DEPTH_FORMAT);
    let info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .depth_stencil_state(&depth)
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
        .context("failed to create the raster visibility pipeline")?;
    Ok(pipelines[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::denoise::math as dmath;
    use crate::post::math as pmath;
    use lg_math::{Quat, Transform, Vec2, Vec3};

    #[test]
    fn push_constants_layout() {
        let push = RasterPush {
            view_proj: Mat4::from_scale(Vec3::splat(2.0)),
            rows: [
                [1.0, 2.0, 3.0, 4.0],
                [5.0, 6.0, 7.0, 8.0],
                [9.0, 10.0, 11.0, 12.0],
            ],
            position_address: 0x0000_0001_0000_0010,
            attribute_address: 0x20,
            index_address: 0x30,
            material_address: 0x40,
            instance_id: 7,
            lod_bias: -0.5,
        };
        let b = push.to_bytes();
        assert_eq!(b.len(), RasterPush::SIZE as usize);
        assert_eq!(RasterPush::SIZE, 152);
        let f = |o: usize| f32::from_ne_bytes(b[o..o + 4].try_into().unwrap());
        let u = |o: usize| u32::from_ne_bytes(b[o..o + 4].try_into().unwrap());
        assert_eq!(f(0), 2.0); // view_proj[0][0]
        assert_eq!((f(64), f(76), f(80), f(108)), (1.0, 4.0, 5.0, 12.0)); // rows
        assert_eq!((u(112), u(116)), (0x10, 1)); // position_address (low, high)
        assert_eq!(u(120), 0x20);
        assert_eq!(u(128), 0x30);
        assert_eq!(u(136), 0x40);
        assert_eq!(u(144), 7);
        assert_eq!(f(148), -0.5);
    }

    fn device_depth(m: Mat4, p: Vec3) -> (Vec3, f32) {
        let c = m * p.extend(1.0);
        (c.truncate() / c.w, c.w)
    }

    #[test]
    fn reversed_z_maps_near_to_one_and_far_to_zero_keeping_xy() {
        let proj = dmath::projection(1.2, 16.0 / 9.0);
        let rev = reverse_z(proj);
        for z in [dmath::Z_NEAR, 1.0, 10.0, dmath::Z_FAR] {
            let p = Vec3::new(0.3 * z, -0.2 * z, -z);
            let (a, wa) = device_depth(proj, p);
            let (b, wb) = device_depth(rev, p);
            assert!((a.x - b.x).abs() < 1e-5 && (a.y - b.y).abs() < 1e-5);
            assert!((wa - wb).abs() < 1e-5);
            assert!((a.z + b.z - 1.0).abs() < 1e-5, "z {z}: {} vs {}", a.z, b.z);
        }
        let (near, _) = device_depth(rev, Vec3::new(0.0, 0.0, -dmath::Z_NEAR));
        let (far, _) = device_depth(rev, Vec3::new(0.0, 0.0, -dmath::Z_FAR));
        assert!((near.z - 1.0).abs() < 1e-5);
        assert!(far.z.abs() < 1e-5);
    }

    #[test]
    fn jittered_projection_samples_at_pixel_center_plus_jitter() {
        // `jitter` is where the *sample* moves (the RT path's ray through a pixel center
        // goes through `pixel + 0.5 + jitter` of the unjittered image). Equivalently a
        // fixed scene point lands `-jitter` pixels away in the jittered image: the
        // rasterizer, testing pixel centers, then samples the scene at center + jitter.
        let size = Vec2::new(1920.0, 1080.0);
        let proj = dmath::projection(1.2, size.x / size.y);
        let jitter = Vec2::new(0.25, -0.375);
        let jittered = reverse_z(pmath::jittered_projection(proj, jitter, size));
        let p = Vec3::new(1.0, 0.5, -7.0);
        let (a, _) = device_depth(reverse_z(proj), p);
        let (b, _) = device_depth(jittered, p);
        // NDC -> pixels: half the size per NDC unit.
        let moved = (b.truncate() - a.truncate()) * size * 0.5;
        assert!(
            (moved + jitter).length() < 1e-3,
            "moved {moved}, jitter {jitter}"
        );
        // Depth is not jittered.
        assert!((a.z - b.z).abs() < 1e-6);
    }

    #[test]
    fn world_position_reconstruction_from_both_depths() {
        let camera = Transform {
            translation: Vec3::new(3.0, 1.7, -2.0),
            rotation: Quat::from_rotation_y(0.7) * Quat::from_rotation_x(-0.2),
            ..Transform::IDENTITY
        };
        let size = Vec2::new(1280.0, 720.0);
        let proj = pmath::jittered_projection(
            dmath::projection(1.1, size.x / size.y),
            Vec2::new(0.3, -0.1),
            size,
        );
        let view = dmath::view_matrix(&camera);
        let cam_to_world = dmath::camera_to_world(&camera);
        let rev_view_proj = reverse_z(proj) * view;
        for world in [
            Vec3::new(5.0, 1.0, -9.0),
            Vec3::new(-20.0, 0.0, -60.0),
            Vec3::new(3.5, 1.6, -3.0),
        ] {
            let clip = rev_view_proj * world.extend(1.0);
            assert!(clip.w > 0.0, "point must be in front of the camera");
            let ndc = clip.truncate() / clip.w;
            // Linear view depth = clip w (the forward distance).
            let view_depth = -(view * world.extend(1.0)).z;
            assert!((view_depth - clip.w).abs() < 1e-3);
            let a = world_from_view_depth(ndc.truncate(), view_depth, proj.inverse(), cam_to_world);
            assert!((a - world).length() < 1e-3, "{a} vs {world}");
            let b = world_from_device_depth(ndc.truncate(), ndc.z, rev_view_proj.inverse());
            assert!((b - world).length() < 2e-3, "{b} vs {world}");
        }
    }
}
