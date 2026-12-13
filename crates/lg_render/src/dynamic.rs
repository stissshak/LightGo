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
use lg_math::{Transform, Vec3, Vec4};

use crate::scene::{GpuMaterial, GpuMesh, GpuMeshInfo, MaterialTable};
use crate::vulkan::accel::FrameTlas;
use crate::vulkan::device::Device;
use crate::vulkan::memory::{Buffer, GpuAllocator, MemoryLocation};

/// Identifies a mesh registered with [`crate::Renderer::add_mesh`].
///
/// Only valid for the renderer that returned it. It stays valid across `load_scene`
/// (dynamic meshes do not belong to the level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeshHandle(pub(crate) u32);

/// Surface parameters of a dynamic mesh: an untextured glTF-style PBR material.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaterialDesc {
    /// Linear RGBA (not sRGB: `0.5` is half the light, not "middle grey on screen").
    pub base_color: Vec4,
    /// 0 = dielectric, 1 = metal.
    pub metallic: f32,
    /// 0 = mirror, 1 = fully rough.
    pub roughness: f32,
    /// Emitted light, linear RGB (0 = none). Not a light source: it only makes the
    /// surface itself bright (rocket glow, muzzle flash).
    pub emissive: Vec3,
}

impl MaterialDesc {
    /// A rough, non-metallic material of one color.
    #[must_use]
    pub fn from_color(base_color: Vec4) -> Self {
        Self {
            base_color,
            metallic: 0.0,
            roughness: 0.6,
            emissive: Vec3::ZERO,
        }
    }

    fn gpu(&self) -> GpuMaterial {
        let mut m = GpuMaterial::plain(self.base_color, self.metallic, self.roughness);
        m.emissive = self.emissive.extend(0.0).to_array();
        m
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
    /// Stable identity of this object across frames (any number unique among this
    /// frame's dynamic instances, e.g. derived from a player id); 0 = none. The renderer
    /// remembers each keyed instance's transform for one frame to compute per-object
    /// motion vectors, so the denoiser can follow moving objects (see
    /// `docs/learn/14-denoising.md`). Unkeyed instances are treated as static: they do not
    /// smear, but their pixels restart their history every frame they move.
    pub key: u64,
}

impl DynamicInstance {
    /// `mesh` at `transform`, untinted, unkeyed.
    #[must_use]
    pub fn new(mesh: MeshHandle, transform: Transform) -> Self {
        Self {
            mesh,
            transform,
            color_tint: None,
            key: 0,
        }
    }
}

/// Per-instance data as the shader reads it (`struct InstanceData` in `rt_scene.comp`,
/// binding 4, std430: seven vec4 = 112 bytes). One entry per TLAS instance, static ones
/// included, indexed by `rayQueryGetIntersectionInstanceIdEXT`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuInstanceData {
    /// Multiplies the base color (players' team colors).
    pub tint: [f32; 4],
    /// `xyz` replaces the material's base color *factor* (a level entity's
    /// `MaterialOverride`), blended by `w`: 1 = fully replaced, 0 = no override. The base
    /// color texture still multiplies it, so a recolored tiled floor keeps its tiles. A
    /// separate field rather than a tint, because "make it red" cannot be expressed as a
    /// multiplication of an arbitrary material color (black times anything stays black).
    pub color_override: [f32; 4],
    /// x: roughness, y: metallic, replacing the material's (after its texture) when
    /// `>= 0`; negative = keep the material's. zw: unused.
    pub surface_override: [f32; 4],
    /// `w = 1`: `xyz` replaces the material's emission (linear RGB). `w = 0`: keep it.
    pub emissive_override: [f32; 4],
    /// Rows of the 3x4 matrix moving a world-space point on this instance back to where
    /// it was last frame (`prev_transform * transform⁻¹`; identity when static). The
    /// shader turns that into the pixel's motion vector (`denoise::math::motion_vector`).
    pub motion: [[f32; 4]; 3],
}

impl GpuInstanceData {
    /// Multiply by 1, no override: the material as it is.
    pub const UNTINTED: Self = Self {
        tint: [1.0; 4],
        color_override: [0.0; 4],
        surface_override: [-1.0, -1.0, 0.0, 0.0],
        emissive_override: [0.0; 4],
        motion: Self::NO_MOTION,
    };

    /// Identity rows: the instance did not move.
    pub const NO_MOTION: [[f32; 4]; 3] = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];

    /// The overrides of a level piece (see [`crate::LevelInstance`]).
    #[must_use]
    pub fn with_overrides(
        color: Option<Vec4>,
        roughness: Option<f32>,
        metallic: Option<f32>,
        emissive: Option<Vec3>,
    ) -> Self {
        Self {
            tint: [1.0; 4],
            // Alpha = how much of the override replaces the material's color.
            color_override: color.map_or([0.0; 4], |c| [c.x, c.y, c.z, c.w.clamp(0.0, 1.0)]),
            surface_override: [
                roughness.map_or(-1.0, |r| r.clamp(0.0, 1.0)),
                metallic.map_or(-1.0, |m| m.clamp(0.0, 1.0)),
                0.0,
                0.0,
            ],
            emissive_override: emissive
                .map_or([0.0; 4], |e| e.max(Vec3::ZERO).extend(1.0).to_array()),
            motion: Self::NO_MOTION,
        }
    }
}

/// The dynamic meshes registered so far. Index in these lists = `MeshHandle.0`.
pub struct DynamicMeshes {
    meshes: Vec<GpuMesh>,
    infos: Vec<GpuMeshInfo>,
    /// One material per mesh (same index).
    materials: Vec<GpuMaterial>,
    /// `materials` on the GPU, rebuilt by every `push` (the mesh infos point into it).
    table: Option<MaterialTable>,
}

impl DynamicMeshes {
    pub fn new() -> Self {
        Self {
            meshes: Vec::new(),
            infos: Vec::new(),
            materials: Vec::new(),
            table: None,
        }
    }

    /// Register an uploaded mesh with its own material; returns its handle. Rebuilds the
    /// material table: only call while the GPU is idle (`add_mesh` waits for it).
    pub fn push(
        &mut self,
        device: &Device,
        allocator: &GpuAllocator,
        mesh: GpuMesh,
        material: MaterialDesc,
    ) -> Result<MeshHandle> {
        let handle = MeshHandle(u32::try_from(self.meshes.len())?);
        // One material per dynamic mesh: simplest, and the table stays tiny.
        let mut materials = self.materials.clone();
        materials.push(material.gpu());
        let table = MaterialTable::new(device, allocator, "dynamic materials", &materials)?;
        self.meshes.push(mesh);
        self.materials = materials;
        // The new table has new addresses: re-point every dynamic mesh at it.
        self.infos = self
            .meshes
            .iter()
            .enumerate()
            .map(|(i, m)| m.info(table.address(i)))
            .collect();
        self.table = Some(table);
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
        // Seven vec4: 112 bytes, so `instance_data[id]` strides 112 bytes in the shader
        // (a multiple of 16: std430 rounds a struct of vec4s up to 16).
        assert_eq!(size_of::<GpuInstanceData>(), 112);
        assert_eq!(std::mem::offset_of!(GpuInstanceData, motion), 64);
        let identity = crate::denoise::history::affine_rows(lg_math::Mat4::IDENTITY);
        assert_eq!(GpuInstanceData::NO_MOTION, identity);
    }

    #[test]
    fn overrides_encode_as_the_shader_expects() {
        let none = GpuInstanceData::with_overrides(None, None, None, None);
        assert_eq!(none, GpuInstanceData::UNTINTED);
        let all = GpuInstanceData::with_overrides(
            Some(Vec4::new(1.0, 0.0, 0.0, 1.0)),
            Some(1.5),
            Some(0.25),
            Some(Vec3::new(2.0, -1.0, 0.0)),
        );
        assert_eq!(all.color_override, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(all.surface_override[..2], [1.0, 0.25], "roughness clamped");
        assert_eq!(all.emissive_override, [2.0, 0.0, 0.0, 1.0]);
        // Alpha 0 = keep the material's color (override only roughness, say).
        let keep = GpuInstanceData::with_overrides(Some(Vec4::ZERO), Some(0.1), None, None);
        assert_eq!(keep.color_override[3], 0.0);
    }

    #[test]
    fn capacity_grows_in_powers_of_two() {
        assert_eq!(grown_capacity(3, 16), 16);
        assert_eq!(grown_capacity(17, 16), 32);
        assert_eq!(grown_capacity(64, 16), 64);
        assert_eq!(grown_capacity(65, 16), 128);
    }
}
