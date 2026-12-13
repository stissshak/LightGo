//! The scene on the GPU: per-mesh geometry buffers + BLAS, the mesh-info and material
//! tables the shader reads, and the TLAS instance list.
//!
//! Two kinds of meshes share the tables:
//! - **static** meshes come from the level ([`GpuScene`], replaced by `load_scene`);
//! - **dynamic** meshes are registered at run time with `Renderer::add_mesh` (player
//!   models...) and drawn wherever the caller says, every frame ([`DynamicMeshes`], see
//!   `dynamic.rs`).
//!
//! [`ShadingTables`] concatenates both into the GPU tables: static meshes first, then
//! dynamic ones; same for materials.
//!
//! How the compute shader finds the triangle it hit (see `shaders/rt_scene.comp`):
//!
//! ```text
//! ray query hit
//!   -> instanceCustomIndex   (we store the mesh's *table* index there, see `accel::instance`)
//!   -> mesh_infos[mesh]      (storage buffer, binding 2: {vertex address, index address,
//!                             material index})
//!   -> Indices(index address).i[3 * primitive + k]     (buffer reference = GPU pointer)
//!   -> Vertices(vertex address).v[...]                 (position + normal)
//!   -> materials[material]   (storage buffer, binding 3)
//! ray query hit
//!   -> instanceId            (position in this frame's TLAS instance array, set by Vulkan)
//!   -> instance_data[id]     (per-frame storage buffer, binding 4: color tint and
//!                             override)
//! ```
//!
//! Why device addresses instead of one descriptor per vertex buffer? A ray can hit *any*
//! mesh in the scene, so the shader needs access to all of them at once. With descriptors
//! that means arrays of buffer descriptors (and "descriptor indexing" features); with
//! buffer device addresses it is just a 64-bit number per mesh in a table. Simpler, and it
//! is how most ray tracing renderers do it. Details: `docs/learn/05-scenes-and-shadows.md`.

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::{MeshAsset, SceneAsset};

use crate::dynamic::{DynamicMeshes, GpuInstanceData};
use crate::vulkan::accel::{self, AccelerationStructure, TriangleMesh};
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, one_time_submit};

/// One vertex as the shader reads it: position then normal, 6 tightly packed floats
/// (24 bytes). Position first, so the same buffer is also the BLAS build input (see
/// `accel::TriangleMesh`: it reads 3 floats at the start of every `stride` bytes).
pub type GpuVertex = [f32; 6];

/// One entry of the mesh-info table, laid out like `struct MeshInfo` in the shader
/// (std430: `uvec2, uvec2, uint, uint` = offsets 0, 8, 16, 20; 24 bytes total).
///
/// A device address is a 64-bit integer. The shader reads it as a `uvec2` (low, high
/// 32-bit halves, which is exactly how a little-endian `u64` sits in memory) via
/// `GL_EXT_buffer_reference_uvec2`, so we do not need the optional `shaderInt64` feature.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuMeshInfo {
    pub vertex_address: u64,
    pub index_address: u64,
    /// Index into the material table. Stored *relative to its own list* (scene or dynamic
    /// materials) and offset by [`ShadingTables::new`] when the tables are concatenated.
    pub material: u32,
    pub _pad: u32,
}

/// One material, like `struct Material` in the shader (a single vec4: 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GpuMaterial {
    pub base_color: [f32; 4],
}

/// The glTF default material (used by primitives without one): plain light grey.
const DEFAULT_MATERIAL: GpuMaterial = GpuMaterial {
    base_color: [0.8, 0.8, 0.8, 1.0],
};

/// One uploaded mesh. All of it must stay alive while the mesh may be drawn: the BLAS for
/// ray traversal, the buffers because the shader reads normals/indices from them.
pub struct GpuMesh {
    pub blas: AccelerationStructure,
    vertices: Buffer,
    indices: Buffer,
}

impl GpuMesh {
    /// Upload one mesh's vertices and indices and build its BLAS. Blocks until the GPU is
    /// done (load time only).
    pub fn upload(device: &Device, allocator: &GpuAllocator, mesh: &MeshAsset) -> Result<Self> {
        // The buffers are build inputs (device address + AS read) *and* read by the
        // shader through buffer references (device address is all that needs).
        let geometry_usage = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
            | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;
        let vertices: Vec<GpuVertex> = mesh
            .positions
            .iter()
            .zip(&mesh.normals)
            .map(|(p, n)| [p.x, p.y, p.z, n.x, n.y, n.z])
            .collect();
        let vertex_buffer = Buffer::new_with_data(
            device,
            allocator,
            &format!("{} vertices", mesh.name),
            &vertices,
            geometry_usage,
        )?;
        let index_buffer = Buffer::new_with_data(
            device,
            allocator,
            &format!("{} indices", mesh.name),
            &mesh.indices,
            geometry_usage,
        )?;
        let blas = accel::build_blas(
            device,
            allocator,
            &format!("{} BLAS", mesh.name),
            &TriangleMesh {
                vertices: &vertex_buffer,
                vertex_count: u32::try_from(vertices.len())?,
                vertex_stride: size_of::<GpuVertex>() as u64,
                indices: &index_buffer,
                index_count: u32::try_from(mesh.indices.len())?,
            },
        )?;
        Ok(Self {
            blas,
            vertices: vertex_buffer,
            indices: index_buffer,
        })
    }

    /// This mesh's mesh-info entry, using material `material` (relative index).
    pub fn info(&self, material: u32) -> GpuMeshInfo {
        GpuMeshInfo {
            vertex_address: self.vertices.device_address,
            index_address: self.indices.device_address,
            material,
            _pad: 0,
        }
    }
}

/// The level: its meshes (BLAS + buffers), CPU copies of its table entries, and one TLAS
/// instance per placed level piece.
pub struct GpuScene {
    /// TLAS instances of the level: one per scene node after `upload`, or whatever the
    /// game last gave to `Renderer::set_level_instances`. Copied into the per-frame TLAS
    /// every frame, followed by that frame's dynamic instances. CPU-side only, so it may
    /// be replaced at any time (frames in flight have their own copies).
    pub instances: Vec<vk::AccelerationStructureInstanceKHR>,
    /// Shading data of `instances`, same order and length (color override).
    pub instance_data: Vec<GpuInstanceData>,
    /// Mesh-info entries, index = scene mesh index (materials relative to `materials`).
    pub mesh_infos: Vec<GpuMeshInfo>,
    pub materials: Vec<GpuMaterial>,
    /// Must live as long as the scene: the instances point at these BLASes and the
    /// mesh-info table at these buffers. Index = scene mesh index.
    pub meshes: Vec<GpuMesh>,
}

impl GpuScene {
    /// An empty scene: nothing to hit.
    pub fn empty() -> Self {
        Self {
            instances: Vec::new(),
            instance_data: Vec::new(),
            mesh_infos: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        }
    }

    /// Upload every mesh once (vertex + index buffers, BLAS) and build the instance list.
    /// Blocks until the GPU is done (load time only).
    pub fn upload(device: &Device, allocator: &GpuAllocator, scene: &SceneAsset) -> Result<Self> {
        // glTF primitives without a material use the default one, appended at the end.
        let default_material = u32::try_from(scene.materials.len())?;
        let mut materials: Vec<GpuMaterial> = scene
            .materials
            .iter()
            .map(|m| GpuMaterial {
                base_color: m.base_color.to_array(),
            })
            .collect();
        materials.push(DEFAULT_MATERIAL);

        let mut meshes = Vec::with_capacity(scene.meshes.len());
        let mut mesh_infos = Vec::with_capacity(scene.meshes.len());
        for mesh in &scene.meshes {
            let gpu = GpuMesh::upload(device, allocator, mesh)?;
            mesh_infos.push(gpu.info(match mesh.material {
                Some(m) => u32::try_from(m)?,
                None => default_material,
            }));
            meshes.push(gpu);
        }

        // instanceCustomIndex is only 24 bits wide.
        anyhow::ensure!(meshes.len() < (1 << 24), "too many meshes for a TLAS");
        let instances = scene
            .nodes
            .iter()
            .map(|node| {
                let mesh = meshes
                    .get(node.mesh)
                    .with_context(|| format!("node '{}' references a missing mesh", node.name))?;
                // Custom index = mesh index: the shader's key into `mesh_infos`. Scene
                // meshes come first in the table, so their table index is their own index.
                Ok(accel::instance(
                    &mesh.blas,
                    node.transform,
                    u32::try_from(node.mesh)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;

        log::info!(
            "Scene uploaded: {} mesh(es), {} material(s), {} instance(s)",
            meshes.len(),
            materials.len(),
            instances.len()
        );
        Ok(Self {
            instance_data: vec![GpuInstanceData::UNTINTED; instances.len()],
            instances,
            mesh_infos,
            materials,
            meshes,
        })
    }
}

/// The GPU tables the shader indexes: mesh infos (binding 2) and materials (binding 3).
///
/// Layout: `[scene meshes..., dynamic meshes...]` and `[scene materials..., dynamic
/// materials...]`. So a dynamic mesh's table index is `scene mesh count + handle`, and its
/// material index is shifted by the scene's material count. Rebuilt (small, rare) whenever
/// either list changes: `load_scene` or `add_mesh`.
pub struct ShadingTables {
    pub mesh_infos: Buffer,
    pub materials: Buffer,
}

impl ShadingTables {
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        scene: &GpuScene,
        dynamic: &DynamicMeshes,
    ) -> Result<Self> {
        let material_offset = u32::try_from(scene.materials.len())?;
        let mut infos = scene.mesh_infos.clone();
        infos.extend(dynamic.mesh_infos().iter().map(|info| GpuMeshInfo {
            material: info.material + material_offset,
            ..*info
        }));
        let mut materials = scene.materials.clone();
        materials.extend_from_slice(dynamic.materials());
        // The shader's descriptors must point at *some* valid buffer even with nothing to
        // draw, and Vulkan buffers cannot be 0 bytes: pad empty tables with one dummy entry.
        if infos.is_empty() {
            infos.push(GpuMeshInfo::default());
        }
        if materials.is_empty() {
            materials.push(DEFAULT_MATERIAL);
        }
        let mesh_infos = Buffer::new_with_data(
            device,
            allocator,
            "mesh infos",
            &infos,
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        let materials = Buffer::new_with_data(
            device,
            allocator,
            "materials",
            &materials,
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        make_uploads_visible_to_shaders(device)?;
        Ok(Self {
            mesh_infos,
            materials,
        })
    }
}

/// All the uploads above were buffer copies in earlier submissions. Waiting on their fence
/// on the CPU does *not* by itself make the copied data visible to later GPU reads (fences
/// order execution; caches are a separate matter). A barrier does: its first scope covers
/// every earlier command on the queue, including earlier submissions. So one barrier from
/// "all transfer writes" to "compute shader reads" covers every buffer we just uploaded,
/// whether read through a descriptor or a buffer reference.
fn make_uploads_visible_to_shaders(device: &Device) -> Result<()> {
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
