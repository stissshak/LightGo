//! Material textures on the GPU: one "bindless" array of every texture, plus one sampler.
//!
//! ## Why bindless?
//!
//! A rasterizer draws one object at a time and can bind *that* object's textures before
//! each draw call. A ray, however, can hit *any* object of the scene, so the shader must
//! be able to reach every texture at once and pick one with a number that comes from the
//! material it hit. Vulkan's **descriptor indexing** (core in 1.2) makes that possible:
//!
//! ```glsl
//! layout(set = 1, binding = 0) uniform sampler u_sampler;
//! layout(set = 1, binding = 1) uniform texture2D u_textures[];   // runtime-sized
//! ...
//! textureLod(sampler2D(u_textures[nonuniformEXT(index)], u_sampler), uv, lod)
//! ```
//!
//! - **runtime-sized array**: the shader does not know the count; the set is allocated
//!   with [`MAX_TEXTURES`] slots (variable descriptor count).
//! - **partially bound**: slots that were never written are fine as long as the shader
//!   never reads them. Freed slots are simply left stale.
//! - **update after bind**: slots may be (re)written while command buffers that use the
//!   set are still pending, as long as those command buffers do not read *those* slots.
//!   That is what lets the editor import a glTF and add its textures while frames are in
//!   flight (new textures go into fresh slots nobody reads yet).
//! - **`nonuniformEXT`**: neighboring pixels in one GPU wave may index different slots;
//!   the qualifier tells the compiler so (without it, results are undefined on hardware
//!   that assumes one descriptor per wave).
//!
//! One sampler for all textures (linear, trilinear between mips, repeat): glTF sampler
//! settings are ignored for now (documented in `lg_assets`).
//!
//! ## Slots
//!
//! Slot 0 is a 1 x 1 white texture, slot 1 a 1 x 1 "flat" normal map (0.5, 0.5, 1).
//! A material slot without a texture points at one of them, so the shader never
//! branches on "has a texture?": white x factor = factor, and a flat normal map leaves
//! the normal unchanged. Real textures start at slot 2 ([`FIRST_FREE_SLOT`]).
//!
//! ## Uploads
//!
//! Each texture is uploaded with its full **mip chain**: level 0 is copied from a staging
//! buffer, then each next level is made by *blitting* (a GPU copy with scaling and linear
//! filtering) the previous one at half size. Color textures (base color, emissive) use an
//! `_SRGB` format, so sampling decodes them to linear; data textures (normal, metal/rough,
//! occlusion) use `_UNORM` and are read as stored. See `docs/learn/13-pbr-materials.md`.

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::DecodedImage;

use crate::vulkan::device::Device;
use crate::vulkan::instance::Instance;
use crate::vulkan::memory::{Buffer, GpuAllocator, Image, MemoryLocation, one_time_submit};
use crate::vulkan::swapchain::color_subresource_range;

/// Slot of the 1 x 1 white texture (base color, metal/rough, occlusion, emissive default).
pub const WHITE_SLOT: u32 = 0;
/// Slot of the 1 x 1 flat normal map.
pub const FLAT_NORMAL_SLOT: u32 = 1;
/// First slot for real textures.
pub const FIRST_FREE_SLOT: u32 = 2;
/// Upper bound of the array (also limited by the GPU, see `Device::max_bindless_textures`).
/// 4096 textures is far more than a level needs; the descriptors cost a few KB.
pub const MAX_TEXTURES: u32 = 4096;

/// How many mip levels a `width x height` texture has: halve until 1 x 1, i.e.
/// `floor(log2(max(width, height))) + 1`. (A 256 x 64 texture: 256, 128, ..., 1 = 9.)
#[must_use]
pub fn mip_count(width: u32, height: u32) -> u32 {
    let largest = width.max(height).max(1);
    u32::BITS - largest.leading_zeros()
}

/// How a texture's texels are interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSpace {
    /// Colors (base color, emissive): sRGB-encoded, decoded to linear when sampled.
    Srgb,
    /// Data (normals, metal/rough, occlusion): used as stored.
    Linear,
}

impl ColorSpace {
    fn format(self) -> vk::Format {
        match self {
            Self::Srgb => vk::Format::R8G8B8A8_SRGB,
            Self::Linear => vk::Format::R8G8B8A8_UNORM,
        }
    }
}

/// The bindless texture array: descriptor set (set 1 of the trace pass), sampler, and the
/// images in its slots.
pub struct TextureArray {
    device: ash::Device,
    pub set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    pub set: vk::DescriptorSet,
    sampler: vk::Sampler,
    /// Index = slot. `None`: free (or never used).
    images: Vec<Option<Image>>,
    capacity: u32,
}

impl TextureArray {
    pub fn new(instance: &Instance, device: &Device, allocator: &GpuAllocator) -> Result<Self> {
        let d = &device.device;
        let capacity = MAX_TEXTURES.min(device.max_bindless_textures);
        anyhow::ensure!(
            capacity >= 64,
            "the GPU allows only {capacity} bindless textures"
        );
        check_formats(instance, device)?;
        let mut this = Self {
            device: d.clone(),
            set_layout: vk::DescriptorSetLayout::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            sampler: vk::Sampler::null(),
            images: Vec::new(),
            capacity,
        };

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(1)
                // FRAGMENT too: the raster visibility pass alpha-tests MASK materials.
                .stage_flags(vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                // SAMPLED_IMAGE = a texture without a sampler; the shader pairs it with
                // the one sampler of binding 0.
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(capacity)
                .stage_flags(vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT),
        ];
        // Per-binding flags (the extension struct must list one entry per binding).
        let flags = [
            vk::DescriptorBindingFlags::empty(),
            vk::DescriptorBindingFlags::PARTIALLY_BOUND
                | vk::DescriptorBindingFlags::UPDATE_AFTER_BIND
                // Only allowed on the last binding: its count is chosen at allocation.
                | vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT,
        ];
        let mut binding_flags =
            vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(1),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(capacity),
        ];
        let counts = [capacity];
        let mut variable = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default()
            .descriptor_counts(&counts);
        // SAFETY: valid device; every handle goes into `this` right away, so `Drop`
        // cleans up on a later failure. The feature bits these flags need were enabled at
        // device creation (device.rs).
        unsafe {
            this.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    // A layout with an UPDATE_AFTER_BIND binding must say so, and its sets
                    // must come from a pool created with the matching flag.
                    .flags(vk::DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL)
                    .bindings(&bindings)
                    .push_next(&mut binding_flags),
                None,
            )?;
            this.pool = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::UPDATE_AFTER_BIND)
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            let layouts = [this.set_layout];
            this.set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(this.pool)
                    .set_layouts(&layouts)
                    .push_next(&mut variable),
            )?[0];
            this.sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    // Trilinear: also blend between the two nearest mip levels, so the
                    // LOD can change smoothly with distance (no visible mip "bands").
                    .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::REPEAT)
                    .address_mode_v(vk::SamplerAddressMode::REPEAT)
                    .address_mode_w(vk::SamplerAddressMode::REPEAT)
                    .min_lod(0.0)
                    .max_lod(vk::LOD_CLAMP_NONE),
                None,
            )?;
            let sampler_info = [vk::DescriptorImageInfo::default().sampler(this.sampler)];
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(this.set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(&sampler_info)],
                &[],
            );
        }

        // The two default textures, in their fixed slots.
        let white = DecodedImage {
            width: 1,
            height: 1,
            rgba8: vec![255; 4],
        };
        let flat = DecodedImage {
            width: 1,
            height: 1,
            rgba8: vec![128, 128, 255, 255],
        };
        let slot = this.upload(
            device,
            allocator,
            "white (default)",
            &white,
            ColorSpace::Srgb,
        )?;
        debug_assert_eq!(slot, WHITE_SLOT);
        let slot = this.upload(
            device,
            allocator,
            "flat normal (default)",
            &flat,
            ColorSpace::Linear,
        )?;
        debug_assert_eq!(slot, FLAT_NORMAL_SLOT);
        Ok(this)
    }

    /// Upload `image` with a full mip chain into a free slot, and return the slot.
    /// Blocks until the GPU is done (load time only).
    ///
    /// Safe while frames are in flight: the slot was free, so no pending frame reads it
    /// (update-after-bind allows writing it).
    pub fn upload(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        image: &DecodedImage,
        space: ColorSpace,
    ) -> Result<u32> {
        let slot = self
            .images
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.images.len());
        anyhow::ensure!(
            (slot as u32) < self.capacity,
            "texture array full ({} textures)",
            self.capacity
        );
        let gpu = upload_mipped(device, allocator, name, image, space.format())
            .with_context(|| format!("failed to upload texture '{name}'"))?;
        let info = [vk::DescriptorImageInfo::default()
            .image_view(gpu.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        // SAFETY: the set is valid; slot `slot` is not read by any pending command buffer
        // (it was free), which is what UPDATE_AFTER_BIND requires; the view outlives every
        // use of the slot (freed only after the device went idle, see `free_from`).
        unsafe {
            self.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(1)
                    .dst_array_element(slot as u32)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&info)],
                &[],
            );
        }
        if slot == self.images.len() {
            self.images.push(Some(gpu));
        } else {
            self.images[slot] = Some(gpu);
        }
        Ok(slot as u32)
    }

    /// Free every texture in slots `first..` (a scene's textures when a new scene
    /// replaces it). Only call while the device is idle: pending frames may read them.
    /// The descriptors stay stale, which "partially bound" allows as long as no material
    /// points at them any more.
    pub fn free_from(&mut self, first: u32) {
        let first = (first as usize).max(FIRST_FREE_SLOT as usize);
        if first < self.images.len() {
            self.images.truncate(first);
        }
    }
}

impl Drop for TextureArray {
    fn drop(&mut self) {
        // SAFETY: the Renderer waits for the device to be idle before dropping. The pool
        // frees its set. Null handles (failed construction) are ignored. Images drop
        // after this (field drop), which is fine: nothing uses them any more.
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_sampler(self.sampler, None);
        }
    }
}

/// Make sure both texture formats can be sampled with linear filtering and blitted (for
/// mip generation). True on every desktop GPU; a clear error beats a validation message.
fn check_formats(instance: &Instance, device: &Device) -> Result<()> {
    let needed = vk::FormatFeatureFlags::SAMPLED_IMAGE
        | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR
        | vk::FormatFeatureFlags::BLIT_SRC
        | vk::FormatFeatureFlags::BLIT_DST
        | vk::FormatFeatureFlags::TRANSFER_DST;
    for space in [ColorSpace::Srgb, ColorSpace::Linear] {
        // SAFETY: plain query on a valid physical device.
        let props = unsafe {
            instance
                .instance
                .get_physical_device_format_properties(device.physical, space.format())
        };
        anyhow::ensure!(
            props.optimal_tiling_features.contains(needed),
            "the GPU cannot sample/blit {:?} textures",
            space.format()
        );
    }
    Ok(())
}

/// Create a mip-mapped image from `image` and fill every level (see the module docs).
fn upload_mipped(
    device: &Device,
    allocator: &GpuAllocator,
    name: &str,
    image: &DecodedImage,
    format: vk::Format,
) -> Result<Image> {
    let (width, height) = (image.width.max(1), image.height.max(1));
    anyhow::ensure!(
        image.rgba8.len() == (width * height * 4) as usize,
        "texture '{name}': {} bytes for {width} x {height} RGBA8",
        image.rgba8.len()
    );
    let max_side = device.limits.max_image_dimension2_d;
    anyhow::ensure!(
        width <= max_side && height <= max_side,
        "texture '{name}' is {width} x {height}, the GPU allows {max_side}"
    );
    let levels = mip_count(width, height);
    let mut staging = Buffer::new(
        device,
        allocator,
        &format!("{name} (staging)"),
        image.rgba8.len() as u64,
        vk::BufferUsageFlags::TRANSFER_SRC,
        MemoryLocation::CpuToGpu,
    )?;
    staging.write(0, &image.rgba8)?;
    let gpu = Image::new_2d_mipped(
        device,
        allocator,
        name,
        vk::Extent2D { width, height },
        format,
        levels,
        // TRANSFER_SRC too: each level is the blit source of the next one.
        vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC,
    )?;

    let d = &device.device;
    let level_range = |level: u32| {
        color_subresource_range()
            .base_mip_level(level)
            .level_count(1)
    };
    let barrier = |level: u32,
                   (old, src_stage, src_access): (
        vk::ImageLayout,
        vk::PipelineStageFlags2,
        vk::AccessFlags2,
    ),
                   (new, dst_stage, dst_access): (
        vk::ImageLayout,
        vk::PipelineStageFlags2,
        vk::AccessFlags2,
    )| {
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(src_stage)
            .src_access_mask(src_access)
            .dst_stage_mask(dst_stage)
            .dst_access_mask(dst_access)
            .old_layout(old)
            .new_layout(new)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(gpu.image)
            .subresource_range(level_range(level))
    };
    // The three states a level goes through.
    let undefined = (
        vk::ImageLayout::UNDEFINED,
        vk::PipelineStageFlags2::NONE,
        vk::AccessFlags2::NONE,
    );
    let written = (
        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        vk::PipelineStageFlags2::ALL_TRANSFER,
        vk::AccessFlags2::TRANSFER_WRITE,
    );
    let read_by_blit = (
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        vk::PipelineStageFlags2::ALL_TRANSFER,
        vk::AccessFlags2::TRANSFER_READ,
    );
    // Final: sampled by the ray tracing compute shader of later frames. A barrier's
    // second scope reaches commands in *later submissions* on the queue too, so this
    // makes the texels visible to every frame rendered after this upload.
    let sampled = (
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::PipelineStageFlags2::COMPUTE_SHADER,
        vk::AccessFlags2::SHADER_SAMPLED_READ,
    );

    one_time_submit(device, |cmd| {
        let pipeline_barrier = |barriers: &[vk::ImageMemoryBarrier2<'_>]| {
            // SAFETY: `cmd` is recording; the barriers reference our live image.
            unsafe {
                d.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(barriers),
                );
            }
        };
        // Every level: UNDEFINED -> TRANSFER_DST (contents discarded, about to be written).
        let all: Vec<_> = (0..levels)
            .map(|l| barrier(l, undefined, written))
            .collect();
        pipeline_barrier(&all);
        let region = [vk::BufferImageCopy::default()
            .buffer_offset(0)
            // 0 = tightly packed rows.
            .buffer_row_length(0)
            .buffer_image_height(0)
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .base_array_layer(0)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })];
        // SAFETY: staging holds width * height * 4 bytes; level 0 is TRANSFER_DST.
        unsafe {
            d.cmd_copy_buffer_to_image(
                cmd,
                staging.buffer,
                gpu.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
        }
        // Each level from the previous one: half the size (at least 1), linear filter =
        // a 2x2 box average, the classic mip filter.
        let (mut w, mut h) = (width as i32, height as i32);
        for level in 1..levels {
            pipeline_barrier(&[barrier(level - 1, written, read_by_blit)]);
            let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
            let layers = |mip| {
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(mip)
                    .base_array_layer(0)
                    .layer_count(1)
            };
            let blit = [vk::ImageBlit::default()
                .src_subresource(layers(level - 1))
                .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: w, y: h, z: 1 }])
                .dst_subresource(layers(level))
                .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: nw, y: nh, z: 1 }])];
            // SAFETY: source level is TRANSFER_SRC, destination level TRANSFER_DST; both
            // regions lie inside their levels; the formats support linear blits
            // (`check_formats`).
            unsafe {
                d.cmd_blit_image(
                    cmd,
                    gpu.image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    gpu.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &blit,
                    vk::Filter::LINEAR,
                );
            }
            pipeline_barrier(&[barrier(level - 1, read_by_blit, sampled)]);
            (w, h) = (nw, nh);
        }
        // The last level was only written.
        pipeline_barrier(&[barrier(levels - 1, written, sampled)]);
    })?;
    // `one_time_submit` waited: the staging buffer may go.
    Ok(gpu)
}

#[cfg(test)]
mod tests {
    use super::mip_count;

    #[test]
    fn mip_count_halves_down_to_one_texel() {
        assert_eq!(mip_count(1, 1), 1);
        assert_eq!(mip_count(2, 2), 2);
        assert_eq!(mip_count(256, 256), 9);
        assert_eq!(mip_count(256, 64), 9, "the larger side decides");
        assert_eq!(
            mip_count(300, 10),
            9,
            "non powers of two round down: 300 -> 150 ... 1"
        );
        assert_eq!(mip_count(2048, 2048), 12);
        assert_eq!(mip_count(0, 0), 1, "degenerate input still has one level");
    }
}
