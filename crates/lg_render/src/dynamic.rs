//! Dynamic instances: meshes that move every frame (other players, later props and
//! projectiles), drawn next to the static level.
//!
//! **Static vs dynamic.** The level is uploaded once (`load_scene`) and never moves. A
//! dynamic object has the *same* GPU data (a BLAS, vertex/index buffers, a mesh-info and a
//! material entry) but its *placement* comes from the caller every frame:
//!
//! 1. Once, at load time: [`crate::Renderer::add_mesh`] uploads a [`lg_assets::MeshAsset`],
//!    builds its BLAS and returns a [`MeshHandle`].
//! 2. Every frame: pass a list of [`DynamicInstance`]s (handle + transform + optional tint)
//!    in [`crate::FrameParams::instances`]. The renderer appends one TLAS instance per entry
//!    after the level's instances and rebuilds the TLAS (it does that every frame anyway).
//!
//! Moving an object therefore costs one 64-byte TLAS instance per frame, never a BLAS
//! rebuild: the triangles stay in the model's own space, only the instance matrix changes.
//! Because the objects are in the same TLAS as the level, camera rays *and shadow rays*
//! see them: they cast shadows and receive them with no extra code.
//!
//! **How the shader tells instances apart.** Two different per-instance numbers:
//! - `instanceCustomIndex` (24 bits, *we* choose it): the mesh's index in the shared
//!   mesh-info table, which gives the geometry and the material (see `scene.rs`).
//! - `instanceId` (assigned by Vulkan): the instance's *position* in this frame's TLAS
//!   instance array. It indexes the per-frame instance-data buffer (binding 4), which
//!   holds per-*instance* values such as the color tint. Two bots using the same mesh share
//!   a custom index but have different ids, so they can have different tints.
//!
//! Neither needs a shader binding table: that is a ray tracing *pipeline* concept, and we
//! use ray queries from a compute shader.

use anyhow::Result;
use ash::vk;
use lg_math::{Transform, Vec4};

use crate::scene::{GpuMaterial, GpuMesh, GpuMeshInfo};
use crate::vulkan::accel::FrameTlas;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, MemoryLocation};

/// Identifies a mesh registered with [`crate::Renderer::add_mesh`].
///
/// Only valid for the renderer that returned it. It stays valid across `load_scene`
/// (dynamic meshes do not belong to the level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeshHandle(pub(crate) u32);

/// Surface parameters of a dynamic mesh. Only a base color for now, like level materials.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaterialDesc {
    /// Linear RGBA (not sRGB: `0.5` is half the light, not "middle grey on screen").
    pub base_color: Vec4,
}

impl MaterialDesc {
    #[must_use]
    pub fn from_color(base_color: Vec4) -> Self {
        Self { base_color }
    }
}

/// One object to draw this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DynamicInstance {
    pub mesh: MeshHandle,
    /// Local -> world placement. For players: feet position + yaw rotation (the player
    /// model's origin is at its feet and it faces -Z, like engine players).
    pub transform: Transform,
    /// Multiplies the material's base color (linear RGB; alpha unused for now). `None` =
    /// the material's own color. Lets many players share one mesh but wear team colors.
    pub color_tint: Option<Vec4>,
}

/// Per-instance data as the shader reads it (`struct InstanceData` in `rt_scene.comp`,
/// binding 4, std430: two vec4 = 32 bytes). One entry per TLAS instance, static ones
/// included, indexed by `rayQueryGetIntersectionInstanceIdEXT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuInstanceData {
    /// Multiplies the base color (players' team colors).
    pub tint: [f32; 4],
    /// `w = 1`: `xyz` replaces the material's base color (a level entity's
    /// `MaterialOverride`); `w = 0`: no override. A separate field rather than a tint,
    /// because "make it red" cannot be expressed as a multiplication of an arbitrary
    /// material color (a black material times anything stays black).
    pub color_override: [f32; 4],
}

impl GpuInstanceData {
    /// Multiply by 1, no override: the material's own color.
    pub const UNTINTED: Self = Self {
        tint: [1.0; 4],
        color_override: [0.0; 4],
    };

    /// The material color replaced by `rgb` (alpha ignored).
    #[must_use]
    pub fn with_override(rgb: Vec4) -> Self {
        Self {
            tint: [1.0; 4],
            color_override: [rgb.x, rgb.y, rgb.z, 1.0],
        }
    }
}

/// The dynamic meshes registered so far. Index in these lists = `MeshHandle.0`.
pub struct DynamicMeshes {
    meshes: Vec<GpuMesh>,
    /// Material index relative to `materials` (offset when the tables are concatenated).
    infos: Vec<GpuMeshInfo>,
    materials: Vec<GpuMaterial>,
}

impl DynamicMeshes {
    pub fn new() -> Self {
        Self {
            meshes: Vec::new(),
            infos: Vec::new(),
            materials: Vec::new(),
        }
    }

    /// Register an uploaded mesh with its own material; returns its handle.
    pub fn push(&mut self, mesh: GpuMesh, material: MaterialDesc) -> Result<MeshHandle> {
        let handle = MeshHandle(u32::try_from(self.meshes.len())?);
        // One material per dynamic mesh: simplest, and the tables stay tiny.
        let material_index = u32::try_from(self.materials.len())?;
        self.materials.push(GpuMaterial {
            base_color: material.base_color.to_array(),
        });
        self.infos.push(mesh.info(material_index));
        self.meshes.push(mesh);
        Ok(handle)
    }

    pub fn get(&self, handle: MeshHandle) -> Option<&GpuMesh> {
        self.meshes.get(handle.0 as usize)
    }

    pub fn len(&self) -> usize {
        self.meshes.len()
    }

    pub fn mesh_infos(&self) -> &[GpuMeshInfo] {
        &self.infos
    }

    pub fn materials(&self) -> &[GpuMaterial] {
        &self.materials
    }
}

/// Everything one frame in flight needs to describe its instances to the GPU: the TLAS
/// (with its instance array) and the matching per-instance shading data.
///
/// Both are rewritten from the CPU every frame, so both must exist once per frame in
/// flight: while the GPU still traces frame N, the CPU is already writing frame N+1's.
pub struct FrameInstances {
    pub tlas: FrameTlas,
    /// Host-visible array of [`GpuInstanceData`], `capacity` entries (binding 4).
    pub data: Buffer,
    capacity: u32,
}

impl FrameInstances {
    pub fn new(
        device: &Device,
        allocator: &GpuAllocator,
        name: &str,
        capacity: u32,
    ) -> Result<Self> {
        let capacity = capacity.max(1); // no 0-byte buffers
        let tlas = FrameTlas::new(device, allocator, name, capacity)?;
        let data = Buffer::new(
            device,
            allocator,
            &format!("{name} instance data"),
            size_of::<GpuInstanceData>() as u64 * u64::from(capacity),
            vk::BufferUsageFlags::STORAGE_BUFFER,
            // CPU writes it every frame, the GPU reads it once: keep it in host-visible
            // memory and skip a staging copy. Reads over PCIe are fine for a few KB.
            MemoryLocation::CpuToGpu,
        )?;
        Ok(Self {
            tlas,
            data,
            capacity,
        })
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Write `data` and record the TLAS rebuild from `instances` (same length, same
    /// order: entry `i` of `data` belongs to instance `i`). The caller must have waited
    /// for this frame slot's fence.
    pub fn record(
        &mut self,
        device: &Device,
        cmd: vk::CommandBuffer,
        instances: &[vk::AccelerationStructureInstanceKHR],
        data: &[GpuInstanceData],
    ) -> Result<()> {
        anyhow::ensure!(
            instances.len() == data.len(),
            "instance list and instance data differ in length"
        );
        // Plain CPU write into mapped memory; vkQueueSubmit makes it visible to the GPU.
        self.data.write(0, data)?;
        self.tlas.record_build(device, cmd, instances)
    }
}

/// How many instances to make room for when `needed` exceed the current capacity: the next
/// power of two, so a game where players keep joining reallocates only a handful of times
/// (16, 32, 64...) instead of once per player.
pub fn grown_capacity(needed: u32, minimum: u32) -> u32 {
    needed
        .max(minimum)
        .checked_next_power_of_two()
        .unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_data_matches_std430() {
        // vec4 tint + vec4 override: 32 bytes, so `instance_data[id]` strides 32 bytes in
        // the shader.
        assert_eq!(size_of::<GpuInstanceData>(), 32);
    }

    #[test]
    fn capacity_grows_in_powers_of_two() {
        assert_eq!(grown_capacity(3, 16), 16);
        assert_eq!(grown_capacity(17, 16), 32);
        assert_eq!(grown_capacity(64, 16), 64);
        assert_eq!(grown_capacity(65, 16), 128);
    }
}
