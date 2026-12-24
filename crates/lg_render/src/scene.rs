//! The scene on the GPU: per-mesh geometry buffers + BLAS, materials and textures, the
//! mesh-info table the shader reads, and the TLAS instance list.
//!
//! Two kinds of meshes share the mesh-info table:
//! - **static** meshes come from the level and its mesh libraries ([`GpuScene`], replaced
//!   by `load_scene`, extended by `append_library`);
//! - **dynamic** meshes are registered at run time with `Renderer::add_mesh` (player
//!   models...) and drawn wherever the caller says, every frame ([`DynamicMeshes`], see
//!   `dynamic.rs`).
//!
//! [`ShadingTables`] concatenates both: static meshes first, then dynamic ones.
//!
//! How the compute shader finds what it hit (see `shaders/rt_scene.comp`):
//!
//! ```text
//! ray query hit
//!   -> instanceCustomIndex   (we store the mesh's *table* index there, see `accel::instance`)
//!   -> mesh_infos[mesh]      (storage buffer, binding 2: four GPU addresses)
//!        .index_address     -> Indices.i[3 * primitive + k]
//!        .position_address  -> Positions.p[...]   (xyz, also the BLAS build input)
//!        .attribute_address -> Attributes.a[...]  (normal, uv, tangent)
//!        .material_address  -> Material           (factors + texture slots)
//!                                -> u_textures[slot] (set 1, bindless array, textures.rs)
//! ray query hit
//!   -> instanceId            (position in this frame's TLAS instance array, set by Vulkan)
//!   -> instance_data[id]     (per-frame storage buffer, binding 4: tint and overrides)
//! ```
//!
//! Why device addresses instead of one descriptor per buffer? A ray can hit *any* mesh in
//! the scene, so the shader needs access to all of them at once. With buffer device
//! addresses that is just a 64-bit number per mesh in a table ("pointers" in GLSL via
//! `GL_EXT_buffer_reference`). Textures cannot be reached by address (an image needs a
//! descriptor), so they go through the bindless descriptor array instead. Details:
//! `docs/learn/05-scenes-and-shadows.md` and `docs/learn/13-pbr-materials.md`.
//!
//! ## Vertex layout: two streams
//!
//! Positions live in their own buffer (12 bytes per vertex); normal, UV and tangent in a
//! second one (36 bytes). The BLAS build reads only positions, and a tightly packed
//! position stream is also what a later depth/visibility raster pass (milestone 7's hybrid
//! renderer) wants to read: no bandwidth wasted on attributes it does not need.

use std::collections::HashMap;
use std::ops::Range;

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::{AlphaMode, DecodedImage, MaterialAsset, MeshAsset, SceneAsset, TextureRef};
use lg_math::{Vec2, Vec4};

use crate::dynamic::{DynamicMeshes, GpuInstanceData};
use crate::textures::{ColorSpace, FLAT_NORMAL_SLOT, TextureArray, WHITE_SLOT};
use crate::vulkan::accel::{self, AccelerationStructure, TriangleMesh};
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, one_time_submit};

/// One vertex position as the shader and the BLAS build read it: 3 tightly packed floats.
pub type GpuPosition = [f32; 3];

/// The other per-vertex data, 9 floats (36 bytes): normal xyz, uv, tangent xyzw. Read in
/// the shader as a float array (std430 would pad a vec3 to 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuAttributes {
    pub normal: [f32; 3],
    pub uv: [f32; 2],
    /// xyz: direction of growing u; w: handedness (±1). All zero = "none": the shader
    /// then derives a tangent from the triangle's UVs.
    pub tangent: [f32; 4],
}

/// One entry of the mesh-info table, laid out like `struct MeshInfo` in the shader
/// (std430: four `uvec2` = 32 bytes).
///
/// A device address is a 64-bit integer. The shader reads it as a `uvec2` (low, high
/// 32-bit halves, which is exactly how a little-endian `u64` sits in memory) via
/// `GL_EXT_buffer_reference_uvec2`, so we do not need the optional `shaderInt64` feature.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuMeshInfo {
    pub position_address: u64,
    pub attribute_address: u64,
    pub index_address: u64,
    /// Address of this mesh's [`GpuMaterial`] (inside a material table buffer).
    pub material_address: u64,
}

/// One material, like `struct Material` in the shader (std430, 96 bytes, only 16-byte
/// vectors so there is no hidden padding).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuMaterial {
    /// Linear RGBA base color factor.
    pub base_color: [f32; 4],
    /// rgb: emissive factor (x strength); w: unused.
    pub emissive: [f32; 4],
    /// x: metallic, y: roughness, z: normal scale, w: occlusion strength.
    pub params: [f32; 4],
    /// x: alpha cutoff (0 = opaque, no alpha test), y: world UV scale (0 = mesh UVs,
    /// see `lg_assets::MaterialAsset::world_uv_scale`), zw: unused.
    pub params2: [f32; 4],
    /// Texture slots: base color, metallic-roughness, normal, occlusion.
    pub textures: [u32; 4],
    /// x: emissive texture slot; yzw: unused.
    pub textures2: [u32; 4],
}

impl GpuMaterial {
    /// A plain untextured material.
    #[must_use]
    pub fn plain(base_color: Vec4, metallic: f32, roughness: f32) -> Self {
        Self {
            base_color: base_color.to_array(),
            emissive: [0.0; 4],
            params: [metallic, roughness, 1.0, 1.0],
            params2: [0.0; 4],
            textures: [WHITE_SLOT, WHITE_SLOT, FLAT_NORMAL_SLOT, WHITE_SLOT],
            textures2: [WHITE_SLOT, 0, 0, 0],
        }
    }
}

/// Used by primitives without a material. The glTF default is white, fully metallic and
/// fully rough, which renders as a dark grey metal; we keep the engine's long-standing
/// light grey *dielectric* instead (a deliberate deviation, documented in docs/learn/13).
pub const DEFAULT_MATERIAL_COLOR: Vec4 = Vec4::new(0.8, 0.8, 0.8, 1.0);

/// A buffer of [`GpuMaterial`]s the shader reads by address.
pub struct MaterialTable {
    buffer: Buffer,
}

impl MaterialTable {
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        materials: &[GpuMaterial],
    ) -> Result<Self> {
        anyhow::ensure!(!materials.is_empty(), "empty material table '{name}'");
        let buffer = Buffer::new_with_data(
            device,
            allocator,
            name,
            materials,
            vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        Ok(Self { buffer })
    }

    /// GPU address of material `index`.
    pub fn address(&self, index: usize) -> u64 {
        self.buffer.device_address + (index * size_of::<GpuMaterial>()) as u64
    }
}

/// One uploaded mesh. All of it must stay alive while the mesh may be drawn: the BLAS for
/// ray traversal, the buffers because the shader reads vertex data from them.
pub struct GpuMesh {
    /// `None` without ray tracing (docs/learn/32): the raster path only reads the buffers.
    pub blas: Option<AccelerationStructure>,
    positions: Buffer,
    attributes: Buffer,
    indices: Buffer,
    /// Indices (3 per triangle): the raster pass draws this many vertices.
    pub index_count: u32,
    /// Object-space bounds (for `Renderer::level_bounds`: the auto-fitted GI volume).
    pub local_aabb: lg_assets::Aabb,
}

impl GpuMesh {
    /// Upload one mesh's vertices and indices and build its BLAS (with ray tracing).
    /// `opaque: false` for alpha-tested materials (see `accel::TriangleMesh::opaque`).
    /// Blocks until the GPU is done (load time only).
    pub fn upload(
        device: &Device,
        allocator: &GpuAllocator,
        mesh: &MeshAsset,
        opaque: bool,
    ) -> Result<Self> {
        anyhow::ensure!(
            mesh.indices.len().is_multiple_of(3) && !mesh.positions.is_empty(),
            "mesh '{}': need a non-empty vertex list and whole triangles",
            mesh.name
        );
        // Positions and indices are BLAS build inputs (device address + AS read) *and*
        // read by the shader through buffer references (device address is all that
        // needs). Attributes are only read by the shader.
        let ray_tracing = device.ray_tracing.is_some();
        let mut geometry_usage = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS;
        if ray_tracing {
            geometry_usage |=
                vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;
        }
        let positions: Vec<GpuPosition> = mesh.positions.iter().map(|p| p.to_array()).collect();
        let attributes = gpu_attributes(mesh);
        let position_buffer = Buffer::new_with_data(
            device,
            allocator,
            &format!("{} positions", mesh.name),
            &positions,
            geometry_usage,
        )?;
        let attribute_buffer = Buffer::new_with_data(
            device,
            allocator,
            &format!("{} attributes", mesh.name),
            &attributes,
            vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let index_buffer = Buffer::new_with_data(
            device,
            allocator,
            &format!("{} indices", mesh.name),
            &mesh.indices,
            geometry_usage,
        )?;
        let blas = if ray_tracing {
            Some(accel::build_blas(
                device,
                allocator,
                &format!("{} BLAS", mesh.name),
                &TriangleMesh {
                    vertices: &position_buffer,
                    vertex_count: u32::try_from(positions.len())?,
                    vertex_stride: size_of::<GpuPosition>() as u64,
                    indices: &index_buffer,
                    index_count: u32::try_from(mesh.indices.len())?,
                    opaque,
                },
            )?)
        } else {
            None
        };
        Ok(Self {
            blas,
            positions: position_buffer,
            attributes: attribute_buffer,
            indices: index_buffer,
            index_count: u32::try_from(mesh.indices.len())?,
            local_aabb: mesh.local_aabb,
        })
    }

    /// This mesh's mesh-info entry, using the material at `material_address`.
    pub fn info(&self, material_address: u64) -> GpuMeshInfo {
        GpuMeshInfo {
            position_address: self.positions.device_address,
            attribute_address: self.attributes.device_address,
            index_address: self.indices.device_address,
            material_address,
        }
    }
}

/// Interleave normal, UV and tangent per vertex; missing UVs/tangents become zeros (no
/// texture coordinates; "derive the tangent in the shader").
fn gpu_attributes(mesh: &MeshAsset) -> Vec<GpuAttributes> {
    (0..mesh.positions.len())
        .map(|i| GpuAttributes {
            normal: mesh.normals.get(i).map_or([0.0; 3], |n| n.to_array()),
            uv: mesh.uvs.get(i).copied().unwrap_or(Vec2::ZERO).to_array(),
            tangent: mesh.tangents.get(i).map_or([0.0; 4], |t| t.to_array()),
        })
        .collect()
}

/// The level and its mesh libraries: meshes (BLAS + buffers), their material tables and
/// textures, CPU copies of the mesh-info entries, and one TLAS instance per placed piece.
pub struct GpuScene {
    /// TLAS instances of the level: one per scene node after `upload`, or whatever the
    /// game last gave to `Renderer::set_level_instances`. Copied into the per-frame TLAS
    /// every frame, followed by that frame's dynamic instances. CPU-side only, so it may
    /// be replaced at any time (frames in flight have their own copies).
    pub instances: Vec<vk::AccelerationStructureInstanceKHR>,
    /// Shading data of `instances`, same order and length (overrides).
    pub instance_data: Vec<GpuInstanceData>,
    /// Mesh-info entries, index = scene mesh index.
    pub mesh_infos: Vec<GpuMeshInfo>,
    /// Must live as long as the scene: the instances point at these BLASes and the
    /// mesh-info table at these buffers. Index = scene mesh index.
    pub meshes: Vec<GpuMesh>,
    /// One material table per uploaded file (the level, then each library). Never
    /// rebuilt, so the material addresses in `mesh_infos` stay valid as libraries are
    /// appended.
    material_tables: Vec<MaterialTable>,
}

impl GpuScene {
    /// An empty scene: nothing to hit.
    pub fn empty() -> Self {
        Self {
            instances: Vec::new(),
            instance_data: Vec::new(),
            mesh_infos: Vec::new(),
            meshes: Vec::new(),
            material_tables: Vec::new(),
        }
    }

    /// Upload every mesh, material and texture of `scene` (see [`GpuScene::append`]) and
    /// build the instance list from its nodes. Blocks until the GPU is done.
    pub fn upload(
        device: &Device,
        allocator: &GpuAllocator,
        textures: &mut TextureArray,
        scene: &SceneAsset,
    ) -> Result<Self> {
        let mut this = Self::empty();
        this.append(device, allocator, textures, scene, "level")?;
        // instanceCustomIndex is only 24 bits wide.
        anyhow::ensure!(this.meshes.len() < (1 << 24), "too many meshes for a TLAS");
        this.instances = scene
            .nodes
            .iter()
            .map(|node| {
                let mesh = this
                    .meshes
                    .get(node.mesh)
                    .with_context(|| format!("node '{}' references a missing mesh", node.name))?;
                // Custom index = mesh index: the shader's key into `mesh_infos`. Scene
                // meshes come first in the table, so their table index is their own index.
                Ok(accel::instance(
                    mesh.blas.as_ref(),
                    node.transform,
                    u32::try_from(node.mesh)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        this.instance_data = vec![GpuInstanceData::UNTINTED; this.instances.len()];
        Ok(this)
    }

    /// Upload the meshes, materials and textures of `asset` *after* the ones already
    /// here (the nodes are ignored: the caller places meshes with instances). Returns the
    /// new meshes' index range. Blocks until the GPU is done.
    ///
    /// Images are decoded here, in parallel on all CPU cores (decoding dominates the load
    /// time of a textured model). An image that cannot be decoded is logged and replaced
    /// by the default texture.
    pub fn append(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        textures: &mut TextureArray,
        asset: &SceneAsset,
        label: &str,
    ) -> Result<Range<usize>> {
        let started = std::time::Instant::now();
        // --- Textures: one GPU texture per (image, color space) actually used ---
        let mut wanted: Vec<(usize, ColorSpace)> = Vec::new();
        for m in &asset.materials {
            for (slot, space) in texture_slots(m) {
                let Some(t) = slot else { continue };
                if !wanted.contains(&(t.image, space)) {
                    wanted.push((t.image, space));
                }
            }
        }
        let mut images_needed: Vec<usize> = wanted.iter().map(|w| w.0).collect();
        images_needed.sort_unstable();
        images_needed.dedup();
        let decoded = decode_parallel(asset, &images_needed);
        let mut slots: HashMap<(usize, ColorSpace), u32> = HashMap::new();
        for &(image, space) in &wanted {
            let Some(Ok(pixels)) = decoded.get(&image) else {
                continue; // logged by decode_parallel
            };
            let name = &asset.images[image].name;
            match textures.upload(device, allocator, name, pixels, space) {
                Ok(slot) => {
                    slots.insert((image, space), slot);
                }
                Err(e) => log::warn!("{label}: {e:#}; using a default texture"),
            }
        }

        // --- Materials (plus the default one, appended last) ---
        let mut materials: Vec<GpuMaterial> = asset
            .materials
            .iter()
            .map(|m| gpu_material(m, &slots))
            .collect();
        let default_material = materials.len();
        materials.push(GpuMaterial::plain(DEFAULT_MATERIAL_COLOR, 0.0, 0.8));
        let table =
            MaterialTable::new(device, allocator, &format!("{label} materials"), &materials)?;

        // --- Meshes ---
        let first = self.meshes.len();
        for mesh in &asset.meshes {
            let material = mesh
                .material
                .filter(|&m| m < asset.materials.len())
                .unwrap_or(default_material);
            let opaque = asset
                .materials
                .get(material)
                .is_none_or(|m| !m.alpha_mode.is_alpha_tested());
            let gpu = GpuMesh::upload(device, allocator, mesh, opaque)?;
            self.mesh_infos.push(gpu.info(table.address(material)));
            self.meshes.push(gpu);
        }
        self.material_tables.push(table);
        log::info!(
            "{label} uploaded in {:.0} ms: {} mesh(es), {} material(s), {} texture(s) from {} \
             image(s)",
            started.elapsed().as_secs_f64() * 1000.0,
            asset.meshes.len(),
            asset.materials.len(),
            slots.len(),
            images_needed.len()
        );
        Ok(first..self.meshes.len())
    }
}

/// The texture slots of a material with the color space each needs.
fn texture_slots(m: &MaterialAsset) -> [(Option<TextureRef>, ColorSpace); 5] {
    [
        (m.base_color_texture, ColorSpace::Srgb),
        (m.metallic_roughness_texture, ColorSpace::Linear),
        (m.normal_texture, ColorSpace::Linear),
        (m.occlusion_texture, ColorSpace::Linear),
        (m.emissive_texture, ColorSpace::Srgb),
    ]
}

/// The GPU form of a material, with texture references turned into array slots (missing
/// or failed textures fall back to the white / flat-normal defaults).
fn gpu_material(m: &MaterialAsset, slots: &HashMap<(usize, ColorSpace), u32>) -> GpuMaterial {
    let slot = |t: Option<TextureRef>, space: ColorSpace, default: u32| {
        t.and_then(|t| slots.get(&(t.image, space)).copied())
            .unwrap_or(default)
    };
    let alpha_cutoff = match m.alpha_mode {
        AlphaMode::Opaque => 0.0,
        // BLEND is drawn as MASK (no transparency yet): with the default cutoff.
        AlphaMode::Mask | AlphaMode::Blend => m.alpha_cutoff.max(1e-4),
    };
    GpuMaterial {
        base_color: m.base_color.to_array(),
        emissive: m.emissive.extend(0.0).to_array(),
        params: [
            m.metallic.clamp(0.0, 1.0),
            m.roughness.clamp(0.0, 1.0),
            m.normal_scale,
            m.occlusion_strength.clamp(0.0, 1.0),
        ],
        params2: [alpha_cutoff, m.world_uv_scale.unwrap_or(0.0), 0.0, 0.0],
        textures: [
            slot(m.base_color_texture, ColorSpace::Srgb, WHITE_SLOT),
            slot(m.metallic_roughness_texture, ColorSpace::Linear, WHITE_SLOT),
            slot(m.normal_texture, ColorSpace::Linear, FLAT_NORMAL_SLOT),
            slot(m.occlusion_texture, ColorSpace::Linear, WHITE_SLOT),
        ],
        textures2: [
            slot(m.emissive_texture, ColorSpace::Srgb, WHITE_SLOT),
            0,
            0,
            0,
        ],
    }
}

/// Decode `images` of `asset` on several threads (scoped threads: they may borrow the
/// asset, and all are joined before returning).
fn decode_parallel(asset: &SceneAsset, images: &[usize]) -> HashMap<usize, Result<DecodedImage>> {
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .min(images.len().max(1));
    let chunk = images.len().div_ceil(threads).max(1);
    let mut out = HashMap::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = images
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|&i| (i, asset.images[i].decode()))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(results) => out.extend(results),
                Err(_) => log::error!("an image decoding thread panicked"),
            }
        }
    });
    for (i, result) in &out {
        if let Err(e) = result {
            log::warn!(
                "texture image '{}': {e:#}; using a default texture",
                asset.images[*i].name
            );
        }
    }
    out
}

/// The GPU table the shader indexes by mesh: mesh infos (binding 2).
///
/// Layout: `[scene meshes..., dynamic meshes...]`, so a dynamic mesh's table index is
/// `scene mesh count + handle`. Rebuilt (small, rare) whenever either list changes:
/// `load_scene`, `append_library` or `add_mesh`.
pub struct ShadingTables {
    pub mesh_infos: Buffer,
}

impl ShadingTables {
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        scene: &GpuScene,
        dynamic: &DynamicMeshes,
    ) -> Result<Self> {
        let mut infos = scene.mesh_infos.clone();
        infos.extend_from_slice(dynamic.mesh_infos());
        // The shader's descriptor must point at *some* valid buffer even with nothing to
        // draw, and Vulkan buffers cannot be 0 bytes: pad an empty table with one entry.
        if infos.is_empty() {
            infos.push(GpuMeshInfo::default());
        }
        let mesh_infos = Buffer::new_with_data(
            device,
            allocator,
            "mesh infos",
            &infos,
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        make_uploads_visible_to_shaders(device)?;
        Ok(Self { mesh_infos })
    }
}

/// All the uploads above were buffer copies in earlier submissions. Waiting on their fence
/// on the CPU does *not* by itself make the copied data visible to later GPU reads (fences
/// order execution; caches are a separate matter). A barrier does: its first scope covers
/// every earlier command on the queue, including earlier submissions. So one barrier from
/// "all transfer writes" to "compute shader reads" covers every buffer we just uploaded,
/// whether read through a descriptor or a buffer reference.
pub(crate) fn make_uploads_visible_to_shaders(device: &Device) -> Result<()> {
    one_time_submit(device, |cmd| {
        let barrier = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_READ)];
        // SAFETY: `cmd` is recording; a global memory barrier references no resources.
        unsafe {
            device.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(&barrier),
            );
        }
    })
    .context("failed to publish scene uploads to shaders")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_structs_match_the_std430_layout() {
        assert_eq!(size_of::<GpuAttributes>(), 36);
        assert_eq!(size_of::<GpuMeshInfo>(), 32);
        assert_eq!(size_of::<GpuMaterial>(), 96);
        assert_eq!(std::mem::offset_of!(GpuMaterial, textures), 64);
    }

    #[test]
    fn materials_map_texture_slots_and_alpha() {
        let mut m = MaterialAsset {
            base_color_texture: Some(TextureRef { image: 3 }),
            normal_texture: Some(TextureRef { image: 4 }),
            // Not uploaded (decode failed): falls back to white.
            emissive_texture: Some(TextureRef { image: 9 }),
            alpha_mode: AlphaMode::Mask,
            alpha_cutoff: 0.25,
            world_uv_scale: Some(0.5),
            ..MaterialAsset::default()
        };
        let slots = HashMap::from([
            ((3, ColorSpace::Srgb), 7),
            ((4, ColorSpace::Linear), 8),
            // Same image as sRGB: must not be picked for a data slot.
            ((4, ColorSpace::Srgb), 99),
        ]);
        let g = gpu_material(&m, &slots);
        assert_eq!(g.textures, [7, WHITE_SLOT, 8, WHITE_SLOT]);
        assert_eq!(g.textures2[0], WHITE_SLOT);
        assert_eq!(g.params2[..2], [0.25, 0.5]);
        m.alpha_mode = AlphaMode::Opaque;
        assert_eq!(
            gpu_material(&m, &slots).params2[0],
            0.0,
            "opaque: no alpha test"
        );
        let plain = gpu_material(&MaterialAsset::default(), &slots);
        assert_eq!(plain.textures[2], FLAT_NORMAL_SLOT);
    }
}
