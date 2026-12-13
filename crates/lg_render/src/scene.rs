//! The scene on the GPU: per-mesh geometry buffers + BLAS, the mesh-info and material
//! tables the shader reads, and the TLAS instance list.
//!
//! How the compute shader finds the triangle it hit (see `shaders/rt_scene.comp`):
//!
//! ```text
//! ray query hit
//!   -> instanceCustomIndex   (we store the mesh index there, see `accel::instance`)
//!   -> mesh_infos[mesh]      (storage buffer, binding 2: {vertex address, index address,
//!                             material index})
//!   -> Indices(index address).i[3 * primitive + k]     (buffer reference = GPU pointer)
//!   -> Vertices(vertex address).v[...]                 (position + normal)
//!   -> materials[material]   (storage buffer, binding 3)
//! ```
//!
//! Why device addresses instead of one descriptor per vertex buffer? A ray can hit *any*
//! mesh in the scene, so the shader needs access to all of them at once. With descriptors
//! that means arrays of buffer descriptors (and "descriptor indexing" features); with
//! buffer device addresses it is just a 64-bit number per mesh in a table. Simpler, and it
//! is how most ray tracing renderers do it. Details: `docs/learn/05-scenes-and-shadows.md`.

use anyhow::{Context, Result};
use ash::vk;
use lg_assets::SceneAsset;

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
struct GpuMeshInfo {
    vertex_address: u64,
    index_address: u64,
    material: u32,
    _pad: u32,
}

/// One material, like `struct Material` in the shader (a single vec4: 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GpuMaterial {
    base_color: [f32; 4],
}

/// The glTF default material (used by primitives without one): plain light grey.
const DEFAULT_MATERIAL: GpuMaterial = GpuMaterial {
    base_color: [0.8, 0.8, 0.8, 1.0],
};

/// One uploaded mesh. All of it must stay alive while the scene is drawn: the BLAS for
/// ray traversal, the buffers because the shader reads normals/indices from them.
struct GpuMesh {
    blas: AccelerationStructure,
    _vertices: Buffer,
    _indices: Buffer,
}

/// Everything the renderer needs to draw a loaded [`SceneAsset`].
pub struct GpuScene {
    /// TLAS instances, one per scene node. Written into the per-frame TLAS every frame,
    /// so moving objects later only means editing this list (the "dynamic path").
    pub instances: Vec<vk::AccelerationStructureInstanceKHR>,
    /// Storage buffer of [`GpuMeshInfo`], indexed by instanceCustomIndex.
    pub mesh_infos: Buffer,
    /// Storage buffer of [`GpuMaterial`].
    pub materials: Buffer,
    /// Never read on the CPU, but must live as long as the scene: the instances point at
    /// these BLASes and the mesh-info table at these buffers.
    _meshes: Vec<GpuMesh>,
}

impl GpuScene {
    /// An empty scene: nothing to hit. The two tables still get one dummy entry each,
    /// because the shader's descriptors must point at *some* valid buffer (and Vulkan
    /// buffers cannot be 0 bytes).
    pub fn empty(device: &Device, allocator: &GpuAllocator) -> Result<Self> {
        let mesh_infos = Buffer::new_with_data(
            device,
            allocator,
            "mesh infos (empty scene)",
            &[GpuMeshInfo::default()],
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        let materials = Buffer::new_with_data(
            device,
            allocator,
            "materials (empty scene)",
            &[DEFAULT_MATERIAL],
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        make_uploads_visible_to_shaders(device)?;
        Ok(Self {
            instances: Vec::new(),
            mesh_infos,
            materials,
            _meshes: Vec::new(),
        })
    }

    /// Upload every mesh once (vertex + index buffers, BLAS) and build the instance list.
    /// Blocks until the GPU is done (load time only).
    pub fn upload(device: &Device, allocator: &GpuAllocator, scene: &SceneAsset) -> Result<Self> {
        // The buffers are build inputs (device address + AS read) *and* read by the
        // shader through buffer references (device address is all that needs).
        let geometry_usage = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
            | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;

        // glTF primitives without a material use the default one, appended at the end.
        let default_material = u32::try_from(scene.materials.len())?;
        let mut material_table: Vec<GpuMaterial> = scene
            .materials
            .iter()
            .map(|m| GpuMaterial {
                base_color: m.base_color.to_array(),
            })
            .collect();
        material_table.push(DEFAULT_MATERIAL);

        let mut meshes = Vec::with_capacity(scene.meshes.len());
        let mut infos = Vec::with_capacity(scene.meshes.len().max(1));
        for mesh in &scene.meshes {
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
            infos.push(GpuMeshInfo {
                vertex_address: vertex_buffer.device_address,
                index_address: index_buffer.device_address,
                material: match mesh.material {
                    Some(m) => u32::try_from(m)?,
                    None => default_material,
                },
                _pad: 0,
            });
            meshes.push(GpuMesh {
                blas,
                _vertices: vertex_buffer,
                _indices: index_buffer,
            });
        }
        if infos.is_empty() {
            infos.push(GpuMeshInfo::default()); // no 0-byte buffers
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
                // Custom index = mesh index: the shader's key into `mesh_infos`.
                Ok(accel::instance(
                    &mesh.blas,
                    node.transform,
                    u32::try_from(node.mesh)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;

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
            &material_table,
            vk::BufferUsageFlags::STORAGE_BUFFER,
        )?;
        make_uploads_visible_to_shaders(device)?;

        log::info!(
            "Scene uploaded: {} mesh(es), {} material(s), {} instance(s)",
            meshes.len(),
            material_table.len(),
            instances.len()
        );
        Ok(Self {
            instances,
            mesh_infos,
            materials,
            _meshes: meshes,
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
